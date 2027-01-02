# Design

mek answers one question for every push: may this merge? It reuses what it already knows, and runs
the rest on machines it starts. [Order](#order)'s steps 1 and 2 are built, and parts of 3 to 6:
[mek/pull-request.js](../mek/pull-request.js) runs on this repository's pull requests. Input reuse does not
yet cover the functions that compile or test. [Reference](#reference), the second half, is for looking things up.

**Decided** by the owner:

- Pipelines are [psychoscript](https://github.com/anomalyco/psychoscript) programs. No YAML.
- The interface is [Rune](https://github.com/anomalyco/rune), on the desktop and in the browser.
- mek links its tools as crates: one-unit, repo-rules, ci-verdict, lock-rules, release-plan and,
  when it is released, ci-setup. It doesn't download them.
- A pipeline says what it wants done, never with which version of a tool. Updating a tool means
  releasing mek. Rust is the exception: each repository pins it in `rust-toolchain.toml`.
- A fork never gets a machine. mek answers what needs none, and GitHub's runners are to do the rest
  (planned: today a fork's machine jobs have no answer).
- Each tenant has a monthly limit for machines and their volumes, and one for boxes. They are records in mek's
  database, read and set over its API and shown at `/limits/` to a signed-in admin, never in a file, a variable or a
  document (owner, 2026-12-26; [below](#the-monthly-limit)). mek enforces each one, not their sum, and mek's own server
  comes on top. There is no default limit: a tenant without one gets no machine. At the limit it is to start the repository's `ci.yml` on GitHub's runners instead, so its
  GitHub App may write to Actions (planned: today no machine starts and the job has no answer). A tenant's limit can
  be made a warning instead, which mek books past and starts machines past (owner, 2026-12-20, for simee's alone;
  [below](#the-monthly-limit)).
- Jobs that need macOS run on the owner's own Mac through a runner that asks mek for work over an
  outgoing connection, only for the owner's repositories, each slot as its own macOS user with no
  network (2026-12-18, #231; [runners.md](runners.md)). Windows and KVM hosts follow the same way.
- A cargo job starts warm on a slot: for a repository the operator names, a few Fly machines that stop
  between jobs, each with its own volume holding that repository's build, read by its later jobs only. A
  job with every slot busy waits a second over how long slots have usually taken to come (at most 90 s), then gets a clean machine (2026-12-19, #162, over forking main's volume
  for each job, which Fly does in about 18 s and then reads over the network; [machines.md](machines.md#warm-slots)).
- Only the owner can read results in mek's own pages, for now: Cloudflare Access signs them in ([access.md](access.md);
  2026-12-30, in place of sign-in with GitHub until that is built). The [GitHub-shaped API](github-api.md) still takes
  its own tokens. People's own
  accounts, with an email address, a password and two-factor, are coming ([accounts.md](accounts.md)).

Decided by the owner on 2026-12-13, for where mek goes after CI. The milestones on GitHub carry them. The
platform around mek (waaagh, grotz, erk, reseetz, tot), provenance, secrets, trust and governance:
[platform.md](platform.md).

- mek is a hosted service with tenants, with a free tier and a paid one ([platform.md](platform.md#mek)).
  This replaced "one owner per install, no tenants" the same day.
- "One second" is from `git push` to the final `mek` verdict. A local `mek` daemon shows the server
  unpushed work, so the push finds its answer ready.
- Whether a result from the owner's own machine counts is a setting: a default per repository, and any
  change or CR can override it either way.
- Settings have a default on mek's server; values stored on the server for a tenant and for a repository
  override it, and a CR overrides those. Stored values are edited in the app, the CLI or the API, each
  change in an audit log; only `admin` or `maintain` may change them ([settings.md](settings.md)). How a
  CR lands is such a setting. Decided 2026-12-16; it replaced "a file in the repository (`mek.toml`)".
- When main goes red, mek finds the merge that broke it and opens an issue with the evidence. An agent
  outside mek (waaagh, Hive, GitHub's) fixes forward. Merging goes on.
- **mek never runs an agent.** It offers an API that agents use and integrates with services that run them
  (Hive, GitHub and others). It may run decision models that classify, score or detect, never an LLM
  ([platform.md](platform.md)).
- Every change gets an independent review from an agent outside mek, and a blocking finding is red like a
  failed test. The owner approves only where the repository's settings ask for it.
- A pipeline can't run a repository's own scripts: every check is a mek function. The scripts it would have run
  became `checkUnsafe`, `shellLint`, `shellTest` and `verify` (`textLint` already was a function)
  ([#37](https://github.com/tinkworks/mek/issues/37)). A repository that needs something new waits for mek to add it.
- Rust and Bazel to start, built on grotz, the first Bazel backend, through the standard remote-execution
  protocol. Other toolchains and backends come as built-in functions, one at a time.
- Code moves to mek (owner, 2026-12-18): mek becomes where a repository's code is stored, and GitHub a mirror
  of it, one repository at a time ([#183](https://github.com/tinkworks/mek/issues/183)). Until a repository
  moves, GitHub stays primary for it and mek mirrors it (#51). Changes as stacked CRs, one per commit,
  stay as decided on 2026-12-13; the owner decides when mek becomes primary for those, asked again as features land.
- mek keeps its own issues (owner, 2027-01-01), in GitHub's shape with mek's own fields ([issues.md](issues.md)).
  mek's issues and CRs have normal numbers from one sequence; GitHub's issues and pull requests are `gh-12` in mek.
  Syncing them with GitHub both ways, decided on 2026-12-13, stays planned at very low priority, and nothing waits for it.
- Git data starts as bare repositories on a Fly volume, served by `git` itself (owner, 2026-12-18,
  [#184](https://github.com/tinkworks/mek/issues/184)); packs move to object storage with refs in Postgres once
  more than one machine serves git or the volume is the bottleneck. GitHub's mirror is the backup meanwhile.
- The limits cover CI and boxes, not mek's own server or grotz (#58). Grotz has its own spending alert and sleeps when idle; mek
  reports the grotz time its own jobs caused (from grotz's history, by client) but does not enforce it. Hosting git
  data has a budget of its own, not set yet.
- A job that needs downloads gets a fetch phase, then runs offline (owner, 2026-12-18,
  [#230](https://github.com/tinkworks/mek/issues/230)). With the network, mek's code downloads files it pins by
  SHA-256 and restores a cache kept by the hash of the files that declare it; then the job's `prepare` commands
  (`bazel fetch`) run; then the command runs with no network. Only main writes main's level of that cache
  ([machines.md](machines.md#the-fetch-phase)). First user: simee's `ondevice-android`, a Bazel build.
- Each push to the default branch runs only the jobs that write something a pull request reads (owner, 2026-12-20,
  [#475](https://github.com/tinkworks/mek/issues/475)): the fetch cache, `bazel()` results, later `main/`. One run at a
  time per repository, always at the newest commit, counted toward the monthly limit
  ([Main's own run](#mains-own-run)). Until then `ci.yml` alone judges main, and it still does.
- mek keeps the list of system packages (owner, 2026-12-20, [#164](https://github.com/tinkworks/mek/issues/164)): a
  repository's settings name packages from a short list that mek pins and ships in its image, starting with `nasm`,
  `mold` and `ffmpeg` ([settings.md](settings.md#packages)). Adding one is a mek release. A tenant can't bring its own
  image. A repository that names none explicitly keeps all of them for now; the default becomes `none` once every
  repository has named its own.

Everything else is a **proposal**.

## From a push to a result

1. GitHub sends a webhook. mek checks its signature before it parses the body, stores the delivery
   once and answers.
2. mek takes the files as they would be on main after the merge ([below](#which-files-are-tested)),
   reads the pipeline file in them and runs it. Each call of one of mek's functions is a job.
3. A job with the same inputs as one that passed before gets that answer. If it needs a machine, only an
   answer from [the same pull request or from main](#who-may-write-the-cache) counts. Its inputs are the
   files it can read, its arguments, mek's version, which fixes the version of every tool, the system packages
   its repository names with their versions ([settings.md](settings.md#packages)), and for a job that uses Rust the
   version of that ([a new one](#a-new-rust-version)).
4. Some jobs need only paths and a few files from GitHub's API, and mek answers them itself. For the
   others it starts one machine for the whole run.
5. Each job gets a check on the commit. The required one, `mek`, is mek's own verdict.

**The program can't make a run green.** mek does, when the program ended well, no call was refused,
and every job it called for passed. A program that ignores a failure, forgets an `await` or calls for
nothing is red.

## Which files are tested

The pull request merged into main, the same everywhere: for the pipeline file, for each job's inputs, on
the machine, and in `ci.yml`. Two changes can each be right and break main together;
the branch alone wouldn't show it.

GitHub [makes that commit](https://docs.github.com/en/rest/pulls/pulls#get-a-pull-request) when mek asks
for the pull request, and `ci.yml` gets the same kind. mek takes it only if its parents are the branch's
commit and main's newest. The checks go on the branch's commit, where GitHub looks for a required one.

- **Not made yet:** `mek` is pending and asks again. After a minute it is red, "not judged".
- **Conflict:** there is no such commit. `mek` is red and says so, and nothing runs. GitHub doesn't start
  `ci.yml` then either. The push that solves the conflict starts a run.
- **main moves:** mek asks for the new merge of every open pull request. A job whose inputs are the same
  keeps its answer, without a machine. If one changed, `mek` is pending again and that job runs, after the
  jobs of new pushes. Two merges within seconds can still break main together; main's own run shows it.
  What these runs cost is summed apart, to see whether they are worth it.
- **Merged:** main runs the jobs that need a machine itself, once, also if its files are the ones already
  tested. An answer from a pull request's machine [isn't shared](#who-may-write-the-cache).

Only pull requests into the default branch are judged, and the layers of a stack on one
([stacks.md](stacks.md)): the question for each is the same, whether it may land there. A check sits on a commit, so with two targets one
commit would have two answers under one name.

## A pipeline

[The one for tinkworks/rust-build](../apps/mek/tests/pipelines/rust-build.js). The hosted mek doesn't check
rust-build yet: its first check runs on pull requests to tinkworks/mek (`MEK_GITHUB_REPOSITORIES` in
`fly.toml`), because the GitHub App belongs to the tinkworks organization and rust-build is still on a
personal account, where that App can't be installed:

```js
// What a pull request to tinkworks/rust-build has to pass.
const { rust, tla, loom } = await plan({
  // A change here runs every check. So does a file that nothing below covers.
  full: [".github/workflows/ci.yml", "mek/**", "ci/**"],
  nothing: ["docs/**", "changelog.d/**", "web/**", ".claude/**"],
  check: {
    rust: { paths: ["**/*.rs", "**/Cargo.toml", "Cargo.lock", "*.md", "docs/benchmarks.md", "scripts/**", ".github/**"] },
    tla: { paths: ["docs/verification/**"] },
    loom: { paths: ["crates/rb-core/src/**", "Cargo.lock"] },
  },
});

await Promise.all([
  // Compiles nothing.
  format(),
  format({ files: ["desktop/src/main.rs"] }),
  textLint(),
  repoRules(),
  lockRules({ warn: ["duplicate", "source"], second: "desktop/Cargo.lock" }),
  dependencyPolicy(),
  unusedDependencies(),
  checkUnsafe(),
  shellLint(),
  shellTest(),
  verify({ check: "tla", when: tla }),

  // Compiles: only when something the Rust checks read has changed.
  lint({ when: rust }),
  lint({ when: rust, features: "all" }),
  lint({ when: rust, features: "all", target: "aarch64-apple-darwin" }),
  lint({ when: rust, features: "all", target: "x86_64-pc-windows-msvc" }),
  docs({ when: rust, features: "all" }),
  test({ when: rust, env: { PBT_SEED: "20261212" } }),
  verify({ check: "loom", when: loom }),

  // A crate that is already released must not break its users by accident.
  ...(change.labels.includes("breaking-change") ? [] : [publicApi()]),
]);
```

Everything starts at once and `await` waits for all of it. A job whose `when` says no gets a check
that says why, and no machine. A `when` without a value, such as a misspelled name, is an error and
not a skip.

It is what rust-build's `ci.yml` runs on a pull request, without the leak check around the tests and
the report they upload.

## Whose pipeline runs

The file is `mek/pull-request.js`.

- **Branch in the repository:** the file as the pull request leaves it, so a change to it is tried out
  by itself. Only people with write access can push there, and the review shows the change.
- **Fork:** the file at the target branch. The one in the fork isn't read. mek asks GitHub who may
  write; it doesn't believe the webhook about that.

A fork's code never runs on mek's machines. mek only reads files of it, such as `Cargo.lock`, with
limits. A job that needs a machine has no answer in a fork's pull request today, so `mek` is red and the
check says why. Planned, not built: the job takes the answer of [`ci.yml`](#what-ciyml-still-does), which
GitHub starts for a fork by itself. The fork can change `ci.yml` too, as it can today: the review has to
look at that.

A machine still runs code nobody here wrote, in the dependencies. So:

- No pipeline and no machine has a secret. A machine gets one token, which reads that commit and
  reports that run's jobs.
- A job has no network. That is closed [inside the machine](#what-a-job-can-touch), not by Fly.
- Machines live in a Fly app with a private network of its own, so they can't reach mek's internal
  port, and they never get the database's URL.

## When someone presses "Re-run"

GitHub tells the App that made a check when someone asks for it again: `check_run` with the action `rerequested`
for one check, `check_suite` with `rerequested` for all of the App's checks on a commit. It is for what a new
commit shouldn't be needed for: a machine broke, GitHub failed, or mek was old. The rules are in
`crates/mek-github/src/rerun.rs`.

**Which run.** Only a check of mek's own App, named `mek`, `mek / Cargo.lock` or `mek / <report>`. The commit must be
the newest of an open pull request, as GitHub says now. If it isn't, mek does nothing and logs that: an old commit is
never judged again, and its answer is never put on a newer one. A merge group's commit is no pull request's newest: the
queue asks again by itself. The default branch has no checks of mek's to run again.

**Which pull request.** Two pull requests can have the same commit (one of them on a stack's lower branch), and then
they share its checks. A press belongs to the pull request whose merge the pressed check's id names, so a red `mek` is
never answered by the other one's green jobs. "All checks" names none: it is a press on the newest `mek`.

- If that pull request is closed or has a newer commit, its answer is nobody's any more, and the press goes to the one
  that still has this commit.
- A check can name no merge that mek has a run of: mek gave up, keeps its runs in memory and restarted, or the
  repository has no pipeline. Then mek takes the pull requests of its own runs on the commit and those that GitHub lists
  for it (the event's own list isn't used: GitHub leaves it empty for a fork). Of those still open at the commit it takes
  the one GitHub has made this merge for, else the one into the default branch, else the first.
- `mek` is one check per commit, so after the round it speaks for the pull request that was pressed, as after any event
  of that one.

**What runs again.** The run gets another `round` in `mek_runs`: the same files, with new jobs.

| Pressed on | Runs again | Keeps its answer |
| --- | --- | --- |
| `mek / <report>` | that job, and the verdict | every other job, a red one too |
| `mek`, or all checks | every job that didn't pass, and the verdict | every job that passed |

- A passed answer is reused as on any run: by its inputs, if it wasn't taken back. If the inputs changed since (mek has
  newer tools), the job runs. A passed job whose inputs can't be named (`test()`, a `bazel()` that reads downloads)
  keeps its answer from the round before, as the files are the same, also if a setting such as `packages` changed since;
  if it is the check that was pressed, it runs.
- A failure is never reused, so a job asked for again that failed does its work again. A red job that wasn't asked for
  keeps its red answer, and `mek` says so under its name, so one re-run job can't make `mek` green alone.
- The program runs again from its first line, with the pull request's labels as they are now. A call it didn't make
  before is a new job and runs.
- If two calls with different `report` names are one job (the same function and options), press the one that comes
  first in the program. Pressed on a later one, the job has kept its answer before mek reaches that call.
- If main has moved and GitHub has made a new merge, the files are others. Then it is an ordinary run on those, and
  nothing is kept but what any run reuses.
- A repository without a pipeline gets its check on `Cargo.lock` judged and posted again.

**Which round speaks.** The newest round of the newest files, from the moment it is opened, and what it says is in
mek's store: a check on GitHub is only a copy, which GitHub can refuse to take. So an earlier round's verdict never
ends a look while the store has a later round of the same files.

- The old verdict is covered by "Running again" before the first job of the round starts. If GitHub refuses that check,
  no job starts, and mek tries again as after any failure of GitHub's. So an old green `mek` never stands over a job
  that has failed since.
- When the tries are used up, the round stays open and what was asked is kept. mek posts "not judged" over the old
  verdict if GitHub takes that. The next event for the pull request, the next press or the next start of mek goes on
  with the round. Until then, if GitHub took no check at all, the commit shows what it showed before the press.
- A round whose verdict was refused has ended in the store, and the commit shows "Running again", which lets nothing
  merge. The next event for the pull request posts the verdict and runs nothing.
- If the store has no round of these files (runs in memory, after a restart), the check on GitHub stands.

**Which answers a round may take.** A job takes an earlier answer only at its first call in the round, or it does its
work in this round. Once the round has the job without an answer, no other round or run answers it: after a restart it
is waited for, or run again.

| Where an answer comes from | May the round take it? |
| --- | --- |
| The round before (`keep`) | At the first call, if mek still knows what was asked and it wasn't this job |
| Equal inputs: an earlier round, main, the pull request below, a local answer | At the first call, as on any run |
| This round's own stored answer, after a restart | Yes |
| This round's machine or Actions run, still going after a restart | Yes: it is waited for |
| A machine of an earlier round that reports late | No: a machine's key names its round |

- What was asked is lost when mek restarts. The round then takes nothing from the one before: a job it has no answer for
  yet is answered by equal inputs at its first call, or runs, also if it had passed. It costs machines that the press
  didn't ask for, and the other way would call a job green that was asked for again and never ran.
- A stop while an answer is being taken over leaves the job without one, so it runs: once too often, never once too few.

**Trust.** The signature is checked before the body is parsed, as for every event. GitHub shows the button only to
people who can write to the repository, but mek has only the event's word for that, so a re-run gives nothing that
a push by the same author wouldn't: it goes the way of any look at the pull request. Whether it is a fork's, the
`trust` setting, the month's limit and the number of machines at once are all asked again now, and nothing of them is
copied from the round before. A fork still gets no machine.

**Repeats.** What was asked is in memory, beside the queue; nothing is polled and there is no timer.

- *The same delivery twice, or two clicks on one check:* once a round has started, `mek` shows "Running again" and each
  job that runs covers its old check. An event for a check that isn't the newest of its name does nothing.
  An event for all checks names no check, so mek remembers the last 64 of them by their signature and ignores a copy,
  unless GitHub failed and mek could do nothing with the first.
- *While the run is still going:* a check that the run is about to answer again needs nothing. One that it won't waits in
  memory for the run's end, then gets a round of its own: its job has ended in this run, the round was asked for
  another job, or it passed before and the round is only for what didn't. A press on `mek` or on all checks waits if a
  job of this run has failed already. Clicks that wait together are one round, which runs
  a passed job too if it was pressed by name.
- *With a new push:* the push wins. The commit isn't the newest any more, so what was asked is dropped, and the push's
  own run judges the new one.
- *mek restarts:* a round that was opened is resumed like any run, also if "Running again" was never posted. What was
  asked is lost with the memory, so each job that the round has no answer for yet runs, or is answered by equal inputs.
  What was asked and has no round yet is lost, and the checks stay as they were: press again.
- *mek has a new judge for `Cargo.lock`* (a new lock-rules, or a change to what mek adds): `lockRules()`'s answer says
  who judged. At the next event of an open pull request whose run has ended, an answer of another judge gets the files
  a new round, as if someone had asked for that job alone: it is judged again, and every other job keeps its answer as
  after a press. If mek restarts in the middle of that round, it goes on as any round does (above). A merge group has no
  rounds for this, so a run of it that has come to its end keeps the old judge's answer.
- *The repository is renamed:* mek finds a commit's runs by the repository's name, so a press then finds no later round
  and posts the first round's verdict. Push a commit instead.

**What the App needs.** Nothing new. [GitHub's documentation](https://docs.github.com/en/webhooks/webhook-events-and-payloads#check_run)
says (read 2026-12-20) that an App with write access to Checks, which mek's has, is subscribed to both events
automatically, and that `rerequested` goes only to the App whose check it is. Neither is in the App's list of events
(`pull_request`, `push`, `workflow_run`), and no delivery of one has been seen yet: after the first click, look for it
under the App's Advanced settings. If none is there, turn on `Check run` and `Check suite` in the App's events.
The same subscription sends each check's `created` and `completed`, which mek ignores.

## When mek restarts

Every deploy restarts mek in the middle of something. psychoscript can save a waiting program, but
only the build that saved it can load it, and a deploy is a new build. So mek saves no programs. It
keeps the jobs in Postgres, each under its run, function and arguments, and after a restart runs the
program again from its first line. A call it has seen gets the same job or its answer, so nothing
starts twice; a test does this to the example. If the new build makes a call differently, that is a new job, and
the run's verdict no longer counts the old one. Machines run on and report when mek is back.

**An answer is stored only under the inputs of what really ran.** What names a job's inputs can change under an open
run: the new build has other tools, or a setting was changed. A job without a machine runs again, with the inputs as they
are now. A machine job may get the report of the machine that ran on, or a new machine, and the store can't tell which:
called again with other inputs than it has, it loses them, so its answer counts for its own run and is never reused.

psychoscript cancels a program's jobs when its run is dropped. mek must not let a shutdown do that.

### When nobody waits for a run

A run that nobody works on any more is ended as cancelled, with why in its summary, never left "running":

| What happened | When the run ends |
| --- | --- |
| A newer push stopped it, or its target moved | At the look at the newer files: "Superseded by" its commit |
| The pull request was closed, or goes into another branch | At the next look at it |
| mek gave up on it, or a bug stopped the look | Then, and the commit gets a red check. A later round that mek gave up on stays open: the next event goes on with it, as what was asked is known only there |
| A deploy or a crash | The next start goes on with it. A merge group's run, or one it can't go on with, ends there. While GitHub doesn't say whether the App is installed, the run stays open for the next event or start |

`Store::end_others` ends every open run of the pull request (or of main's pushes) but the newest files', whichever start
of mek opened it, so one that an earlier version left is found too. Nothing asks for them on a timer. The answers it has
are reused like any other, and its open jobs are cancelled, which is no answer: if the same files are judged again (the
pull request is opened again, or the branch is set back), they get a new round, which runs those jobs. A merge group's
files do too. Main's own run gets none: the next push runs its jobs.

What a run's machines do then: a [sweep](#the-sweep) follows at once. A machine of an earlier start that no run took over it
stops, on a slot too. A job that this mek started it tells to end, and the job's own end then stops the machine and pays for
what it ran, as always; one that still waits for its start gets no machine. Three kinds work to their end instead:

- A job of main's run: it may keep main's crates for later runs.
- A job on a warm slot: the slot's volume outlives it. A checkout that was cut off is made good by the next job, but nobody
  has shown that of a toolchain's install or a build tool's own state.
- A job this mek took over, whose machine may be a slot's.

## The monthly limit

The month starts with the price of the warm slots' volumes booked. Before it starts a machine, mek books the
most that machine can cost, its price times its time limit, in the same transaction that adds up the
month. When the machine is gone, the booking becomes what it did cost. Volumes cost while
nothing runs, so they are booked too; the disks of stopped machines and traffic [are not](#what-fly-bills).

**Fly has no time limit for a machine.** mek's program on it ends it in time, but one that hangs would go
on costing. So mek also asks Fly which machines there are, and removes each that has no owner in Postgres.
The owner is an open run, or the [stock of prepared machines](#machines-prepared-ahead).
Only when that program hangs and mek is down as well does a machine cost more than its booking.

If the sum would pass the limit, no machine starts, and a job that needs one has no answer: `mek` is red
and the check says that the monthly limit is reached. Planned, not built: mek starts
[`ci.yml`](#what-ciyml-still-does) instead, and the jobs that need a machine take its answer.
`mek_machines::decide` holds that choice, but the pipeline doesn't call it. The exact commit goes in that
file's `ref` input, and GitHub
[returns the run's id](https://docs.github.com/en/rest/actions/workflows#create-a-workflow-dispatch-event).
mek follows the id: the run's own commit is the branch's, whatever it tests.

**Where a limit is** (owner, 2026-12-26): in `mek_machine_budget`, one row for a tenant's machines and one, `box:<owner>`,
for its boxes. `PUT /api/owners/{owner}/limits/machines` (or `boxes`) sets it, by a person with an `admin` token, never an
agent; the next booking is held to it, with no restart. Each change is in `mek_machine_limit_log` with who made it. The
amounts are shown to a person who maintains the tenant, over the API, and to mek's admins at `/limits/`. How to set one:
[hosting.md](hosting.md#monthly-limits).

**A limit that only warns** (owner, 2026-12-20): one set with `"warns": true`
books past the limit, with no upper bound. The month's sum counts everything as before;
a check booked past the limit says that the limit is reached (unless mek restarted while it ran), and mek
logs a warning with the amounts. Every other limit is a cap. A box limit may warn as well; there only the log tells.

mek's own server, $6.70 for 30 days, is in no tenant's limit.

**No amount on a check** (owner, 2026-12-22): mek's checks say that the limit is reached and what happens then, never the
limit, what was spent or what a job cost. The amounts are in mek's log and its bookings. An answer stored with amounts,
before this, loses them when it is shown again. A job's time stays on its check, and [the price of its machine](#what-fly-bills)
is public, so what one job cost can still be worked out; the month's sum and the limit aren't shown.

## The interface

One crate, `app/`, for the desktop and the browser. It opens on what needs a person: what is red, on
main or your pull requests, with the first error. Below that, what is running and for how long, and
the month's spending against its limit. A run opens to its jobs, each with its reason, its log and where
its answer came from.

Only the owner can read it, also for a public repository: for now Cloudflare Access signs them in and mek
checks its token ([access.md](access.md)). Without that the routes it reads aren't served; the
[GitHub-shaped API](github-api.md)'s routes need an API token instead. Other people see what mek
posts on GitHub: one `mek` check per commit, with each job's result and reason in its summary
(owner, 2026-12-19: one GitHub write per commit, not one per job). A repository may name a few jobs that also get a check of their own, as each ends: [`report`](#a-jobs-own-answer-report).

## Order

The bullets are proposals, with what to measure to know whether each was worth it.

1. **One check, no machine.** A signed webhook for a pull request, two versions of
   `Cargo.lock` from GitHub's API, lock-rules as a crate, one check posted. No pipeline and no
   database. It runs on tinkworks/mek's own pull requests (the GitHub App is the organization's, and
   rust-build is on a personal account); on rust-build it would save a download. It compares the branch with the commit where it left
   main; the merged files come with step 2.
2. **Pipelines,** with the functions that need no machine: runs and jobs in Postgres, and a job queue
   that sleeps when idle ([hosting.md](hosting.md#how-often-it-asks-the-database)). A run belongs to a set
   of files, not to a pull request, because step 5 runs files that aren't in one.
3. **Reusing results.**
   - *Say what changed.* A job that runs names the input that made its earlier answer useless. Measure:
     the five files that cause the most runs.
   - *Join.* A job that a run of the same pull request or of main has already started is waited for, not
     started again. Another pull request's is [never joined](#who-may-write-the-cache). Measure: how many.
   - *Check the reuse.* Once a day main runs everything, from an empty cache. Measure: answers that were wrong; pull requests
     that were green and broke main; jobs of a pull request that had main's answer.
4. **Machines,** with the monthly limit from the first one, and with `repoRules` and `format`.
   - *[Undeclared files](#what-a-job-can-touch) aren't there.* Measure: how many reads that finds.
   - *[Main's cache](#who-may-write-the-cache) is read-only* for pull requests. Measure: a test that tries
     to write it; the time it costs them, and what main's run after each merge costs.
   - *[Prepared machines](#machines-prepared-ahead),* and a size chosen by run time. Measure first, before
     writing a cache: create and start with the real image; the same jobs on 2, 4 and 8 CPUs.
   - *[Intention first](#no-machine-lost-or-doubled).* Measure: each day, the machines Fly has and mek
     doesn't know; each month, Fly's bill against mek's sum.
   - *A third outcome.* Out of memory or disk, gone, or never started is the machine's fault, not the
     code's. mek tries once more on a new one, the check says so, and nothing is stored for reuse. `mek`
     isn't green without an answer. Measure: how often, and how often the second try passes.
5. **The other functions,** posted beside rust-build's `ci.yml` until both always agree. Only then is
   `mek` the required check, and only after that does `ci.yml` [skip branches](#what-ciyml-still-does).
   - *[Check work before it is pushed](#work-that-isnt-pushed),* the only way to about one second for
     changed code. Measure: pushes that find every answer ready, and their time to a green `mek`.
6. **The interface.**

Measure first, then decide: whether mek's own server should sleep when nothing happens.

# Reference

## Not confirmed

- That Fly's kernel lets a program make a network namespace. Without it, jobs need another way to lose
  their network before step 4 is done.
- How long Fly takes to create or start a machine with an image as large as mek's. Fly says about 300 ms
  in general, under 2 seconds for tiny images, and much slower for large ones.
- How long GitHub takes to deliver a webhook. It is part of every "one second".
- Whether a machine that is created but not started already has its image, so that its first start is quick.
- That Actions can check out GitHub's merge commit by its id after main has moved on.

## What a pipeline can call

Besides the language's own objects, these names are all a program can reach: no network, files,
environment or imports. No function takes a version, a URL, a secret or a shell command.
Of the table's functions, `checkUnsafe`, `dependencyPolicy`, `unusedDependencies` and
`publicApi` are not built yet: a pipeline can't call them.

| Function | Does | With |
| --- | --- | --- |
| `plan(config)` | says which named checks the change needs, and why; with `reach: true`, also the crates the change reaches (`reach.crates`: the changed ones, those whose `reads` in `[package.metadata.one-unit]` name a changed file or a directory that holds one, and those that use them, or every crate when it can't tell, a `reads` it can't read or place in the repository included, never one that the root manifest's `exclude` leaves out of the workspace, which `-p` can't select; a `Cargo.lock` that lists none of the manifests' packages is no list of the workspace, so the answer is every crate), and the workspace's crates that can behave differently on macOS than on Linux (`reach.platforms.macos.crates`, each with `why`, and `reach.platforms.macos.tests`: for each, the tests that can differ as a nextest filterset term, for `test`'s `filter`; scanned in a process of its own; every crate for a fork's change, one that isn't pushed and a merge group of several, and when the scan needs over 128 MiB of memory or 10 s of processor time) | ci-verdict and one-unit, no machine |
| `lockRules({ warn, allowDuplicate, second, stale })` | judges the change to `Cargo.lock`, and to each lockfile `second` names (one path or a list); when a lockfile changed, checks that each one `stale` names is in step with `Cargo.lock` | lock-rules, no machine |
| `a11yLint({ root })` | accessibility mistakes in the [Rune](https://github.com/anomalyco/rune) views under `root`, from their source, read from the git mirror in memory: a finding fails; neutral where the tool can't answer (no view, a file it can't parse), over 1.5 MiB of Rust, over 512 MiB of memory or 45 s of processor time to check it, without a mirror, and for a fork's pull request, whose files the rules (which have no budget) aren't given | rune-a11y-lint, no machine |
| `release({ changelog })` | decides what merging would release: whether the merge raises the root `Cargo.toml`'s version to one with no `v{version}` tag, and then, with a `changelog`, whether that file has an entry for it. Reads the manifest at the target and the merge, the changelog at the merge and the tag | release-plan, no machine |
| `repoRules()` | checks `repo-rules.toml`, in a process of its own; fails, saying which limit, over 256 MiB of memory or 20 s of processor time; no answer when mek's mirror can't be read and the files are over 32 MiB, or over 300, as they come from GitHub's API then | repo-rules |
| `nagz({ allowWarnings })` | lints the merge's Rust files as clippy would, at the levels of their `Cargo.toml`s, attributes and `clippy.toml`, for the lints nagz has ported, from the git mirror in memory: a `deny` finding fails, a `warn` finding fails unless `allowWarnings`, and so does anything nagz didn't check (its exit 4) and a merge that takes over 512 MiB of memory or 45 s of processor time to check, while a `mod` that only some targets lack is a warning shown; neutral with no Rust file, and without a mirror (it never reads a tree file by file through GitHub's API). Named `nagz`, not `lint`, which is clippy on a machine | nagz, no machine |
| `actions({ workflow, inputs })` | a job of the repository's own GitHub Actions, for what mek's machines can't run yet (Windows, `/dev/kvm`): starts `workflow` from the default branch with `inputs` and `ref` (the merge), waits for the run (read every 15 s, at most 90 minutes) and takes its conclusion. Never for a fork's pull request. Needs the App's Actions write | GitHub's runners |
| `provenance()` | which changed lines a proven tool call wrote, and which are unaccounted; neutral always ([verification/provenance.md](verification/provenance.md)) | mek's provenance log, no machine |
| `format({ files, workspace })` | rustfmt: `files` alone, or else every package of the workspace at once (`mek tool fmt`; simee's 44 packages in 4.0 s on 4 cores against `cargo fmt --check`'s 14.5 s, measured 2026-12-19 in a cloud container) | the repository's toolchain |
| `lint({ features, target, ... })` | clippy, warnings fail; takes the build options below | the toolchain |
| `clippy({ sets, packages })` | clippy, warnings fail, for every target and feature set in one job (`mek tool clippy`), linting only what each crate's inputs changed: see [`clippy()`](#clippy) | the toolchain |
| `check({ packages, target, locked, ... })` | `cargo check`, for a target nothing else builds (`wasm32-unknown-unknown`); takes the build options below. `locked: true` checks only that `Cargo.lock` is in step with the manifests (`cargo metadata --locked`, nothing compiled) and takes only `workspace` | the toolchain |
| `docs({ features, ... })` | rustdoc, broken links fail, with the `cfg` the call names (rustdoc gets them in `RUSTDOCFLAGS`, not only the compiler); takes the build options below | the toolchain |
| `test({ features, packages, env, incremental, profile, threads, ignored, filter, partition, archive, workspace })` | the tests; `ignored` is `"only"` or `"include"`, `filter` a nextest filterset (up to 8 KiB), `threads` 1 to 64, `partition` `"m/n"` runs every n-th test from the m-th (nextest's `count:`), so n machines share one build's tests; with `archive: true` and a store, one machine, on a warm slot when one is free, builds an archive (`cargo nextest archive`) and each share runs from it with no build ([machines.md](machines.md#a-partitioned-test-builds-once)) | nextest |
| `coverage({ floor, runs, ... })` | line coverage of the tests, failing under `floor` percent; takes `test`'s options, or `runs`, a list of up to 8 objects of a run's own (`features`, `packages`, `profile`, `threads`, `ignored`, `filter`, `noDefaultFeatures`) whose coverage is merged into one report | cargo-llvm-cov and nextest, pinned in mek's image |
| `pgmigLint({ dir })` | whether the SQL migrations directly in `dir` that the change adds run after the merged ones, and keep to [pgmig](https://github.com/tinkworks/pgmig)'s lint rules at the levels of the base branch's `pgmig.toml`: a finding at `error` fails, one at `warn` is a warning shown, and `-- pgmig:nolint` fails unless that file allows it ([below](#are-a-changes-migrations-safe)) | pinned in mek's image |
| `releaseCheck({ package, checks, features, noDefaultFeatures, env, profile, workspace })` | whether `package`'s release build still works: its binaries under `profile` (`release` by default) without LTO, then each of `checks`, and their size against main's ([below](#does-the-release-build-still-work)) | the toolchain and nextest |
| `rustdoc({ runs, packages, features, ... })` | the lints of `cargo doc --no-deps`, for the `packages` given (`plan`'s `reach.crates`), with none of its output: each crate's rustdoc writes nothing, so none waits for another's `target/doc/.lock`; both lint sets in one pass (as cargo asks and with `--document-private-items`, each diagnostic once); a crate that passed is not linted again while every file of its package (tracked or untracked, not ignored: [rustdoc.md](rustdoc.md#what-it-does)), its flags (`cfg` included, which rustdoc gets), dependencies and the toolchain are the same. `packages` takes up to 512 names and refuses more rather than check some. `runs` is up to 8 objects (`target`, `cfg`, `env`, `features`, `noDefaultFeatures`, `packages`, `profile`) over the call's own options, so the host and the cross targets are one call. Needs no `RUSTDOCFLAGS`: those are the tool's. [Measured](rustdoc.md) | the toolchain |
| `features({ runs, incremental })` | whether 2 to 8 runs, each a call of `lint`, `check`, `docs`, `rustdoc` or `test` with its `features`, `noDefaultFeatures`, `packages` and `profile`, build every registry dependency with the same features: one that differs is rebuilt, with all above it, by the next command on one target directory. Reads each command's unit graph, compiles nothing | the toolchain |
| `goFormat({ workspace })` | `gofmt -d` over every Go file below `workspace`: one it would change fails, with the diff, and so does a tree with no Go file; vendored and generated files count | pinned in mek's image |
| `goTest({ workspace })` | `go vet ./...`, then `go test ./...` in the module at `workspace`, whatever vet says. A module with no tests passes on vet alone, and the log says so; one with no package fails. `go mod download` first, from proxy.golang.org only, checked against `go.sum`; the tests have no network. The image's Go: a `go.mod` that asks for a newer one, or a module the proxy doesn't have, stops the download, and the call gets no answer | pinned in mek's image |
| `pythonLint({ workspace, tools })` | `ruff check`, `ruff format --check` and `mypy` in the project at `workspace` (the directory of its `uv.lock`), as the repository configures them: a file its `exclude` or mypy's `files` leaves out isn't checked, and ruff passes when that is every file. `tools` picks some of `ruff`, `ruff-format` and `mypy`. `uv sync --locked` first installs the lockfile's `dev` group into `.venv`: their versions are the repository's, and a tool that isn't in it fails. A lockfile behind `pyproject.toml` stops the install, and the call gets no answer | the repository's `uv.lock`; uv pinned in mek's image, Ubuntu's python3 |
| `pythonTest({ paths })` | `python3 -I -m unittest discover -s` each directory `paths` names | Ubuntu's python3 |
| `textLint({ tools })` | spelling and links: `typos`, and `lychee --offline` (links within the repository, as its `lychee.toml` says, or else in the Markdown; no other file configures lychee, it keeps no cache, and a key that would run a program, write a file or skip the check, such as `preprocess` or `output`, fails); `tools` picks some | pinned in mek's image |
| `shellLint({ tools })` | shell scripts and workflows: shellcheck and `shfmt -d` over the scripts `shfmt -f` finds (less what `.editorconfig` ignores), actionlint and zizmor over `.github/workflows`, `yamllint --strict` where the repository has a yamllint config; `tools` picks some, in that order | pinned in mek's image |
| `shellTest({ paths, exclude, excludeFile, firstFile })` | the shell scripts' own tests, each run with `bash` from the root (`scripts/*.test.sh`, or the globs `paths` names, `**` across directories), less those `exclude`'s globs match or the file `excludeFile` lists; none matching fails. Those the file `firstFile` lists start first. A script that says `# needs:` a tool the machine lacks fails ([both](machines.md#shell-script-tests)); the lint is `shellLint`. Its machine, any machine, has the `.git` such tests read (`git ls-files`, `git archive`): the commit fetched with `git fetch --depth=1`, so it takes no slot ([machines.md](machines.md#git-on-every-machine)) | pinned in mek's image |
| `together({ checks })` | runs 1 to 16 quick checks on one machine, each a job of its own ([below](#several-checks-on-one-machine-together)) | what the checks need |
| `checkUnsafe()` | `unsafe` only in the crates the repository lists as boundaries | no machine |
| `verify({ check })` | `check` is `"tla"` or `"loom"`; nothing else, and no default. `"tla"`: tlala on each `<Spec>.cfg` in `docs/verification/` (a config with a second name, such as `<Spec>.liveness.cfg`, runs by hand); a violation is red, with tlala's trace in the log. `"loom"`: the `loom_tests` of every package that depends on loom, under `--cfg loom`, on a clean machine. Nothing to check is no pass | the pinned `tlala`; the toolchain |
| `dependencyPolicy()`, `unusedDependencies()`, `publicApi()` | cargo-deny, cargo-shear, cargo-semver-checks | pinned in mek's image |

All but `plan` and `together` also take `when`, `report` and `advisory`; each of `together`'s checks takes its own. `change` is data: the pull request's number, commits and labels.

### `plan`'s `strict`

`strict: true` refuses a file that no pattern covers, as ci-verdict's command does (its library only plans, so mek
does this itself):

- The changed files still there after the merge need a rule. A deleted file, and the old name of a renamed one,
  need none.
- ci-verdict's "own config", `ci-verdict.toml` on a runner, is here `mek/pull-request.js`, which holds `plan`'s
  config. It needs no rule, and a change to it checks every file of the merge, since it can take the rule of a file
  that didn't change. A `ci-verdict.toml` in the repository is no part of this.
- Every file is also checked when the change lists 300 names or more: GitHub's compare lists at most 300 files.
- When the merge's files can't all be listed (GitHub cuts a large tree off), `plan` fails rather than pass.

A refused `plan` is a failed job: its check names up to 100 of the files and `mek` is red. It still answers which
checks the change needs (all of them, for a file without a rule), so the program goes on, unlike a runner's job,
which stops there. Main's own run has no change and refuses nothing. A fork's change is judged by the target's
config, by the same rules.

Unlike ci-verdict's command, mek does not run every check just because the pipeline file changed: put it in `full`
for that (`full: ["mek/**"]`).

### Several checks on one machine: `together`

A machine costs at least a cent and some seconds of boot, which is more than a quick check needs for itself. `together`
runs up to 16 of them side by side on one:

```js
const [text, shell] = await together({ checks: [
  { function: "textLint", report: "text" },
  { function: "shellLint", tools: ["shellcheck", "shfmt"] },
  { function: "check", locked: true, workspace: "website" },
  { function: "pythonTest", paths: ["scripts"], advisory: true },
] });
```

- **What it takes:** `check` with `locked: true`, `features`, `format`, `goFormat`, `goTest`, `pythonLint`,
  `pythonTest`, `shellLint` and `textLint`, with the options each has, but `on`. A build or a test of the workspace needs a machine, and often a slot, of its own.
- **Each check is a job,** the same one as if the program had called the function: its name, `report`, `when`,
  `advisory`, log and verdict, and what it reuses. One with an earlier answer isn't on the machine, and when all have
  one, no machine starts. The call's value is the list of the checks' values, in order.
- **A check mek can't run** (an unknown option, a function not in the list) refuses the whole call, before any job is made.
- How the machine runs them, and what a failure does to the others:
  [machines.md](machines.md#several-checks-on-one-machine).

### A job's own answer: `report`

*Built (#416).* Since #349 `mek` is posted once, when every job has ended, so a required check that hands over one
fast job waits for the slowest (simee's `mek` took 572 to 1411 s on 4 pull requests, 2026-12-20, from the check's
`started_at` to `completed_at`; its own `ci-ok` about 420 s). A call that names a `report` also gets a check of its
own, as soon as that job ends:

```js
await Promise.all([
  bazel({ report: "ondevice-android", when: ondevice, targets: ["//ondevice/android:apks"] }),
  actions({ workflow: "ci-dispatch.yml", inputs: { workflow: "ci", jobs: "windows" } }), // the slow one, no report
]);
```

- **The check** is named `mek / <report>` (`mek / ondevice-android`), on the pull request's commit, posted by mek's App
  like `mek`. The name is the repository's, not the call's: the arguments aren't in it, so it doesn't change when the
  call does, and `report` isn't part of the job, so adding it keeps the job's inputs and every answer reused for it.
  1 to 64 of `A-Z a-z 0-9 . _ -`, never `mek`; one name for one job (two jobs with the same name refuse the run).
- **Which jobs** is the pipeline's, in the repository's own `mek/pull-request.js` at the merged files, so a fork can't
  add one. Only the named jobs cost a write; every other job is in `mek`'s table as before, and a pipeline that names
  nothing posts exactly what it did.
- **Reading it.** `completed` with `success` or `neutral` (skipped by `when`, or by the plan) passes; `failure` is the job's own, whatever the
  others do. No check yet: the job has not ended, until `mek` is `completed`; then it was not planned (the program
  never made the call). `in_progress`: the same commit is being judged again on newer files (the target moved) and the
  job has not ended on them: the older answer is covered by that, never read as this one's.
- **Trust.** Only mek's App posts it and its `external_id` is `<judge> pipeline <merge commit> <name> <outcome>`, so it
  names the exact files and the answer; ` round <n>` follows when the files were [run again](#when-someone-presses-re-run). A new push is a new commit with its own checks.
- **A restart** in the middle of a run keeps it: the run is resumed from the store, the job's answer is the stored
  one, and a check already on GitHub with that id isn't written again.
- **Writes.** One per reported job, as it ends (one more only when an older answer must be covered). At simee's volume
  (about 90 runs a day) one handed-over job is about 90 writes a day, against about 2,700 (an estimate: 30 jobs a run) for updating `mek` after each of
  a run's jobs, and no read of mek's API with a credential in CI (mekkee.com is behind Cloudflare Access).
- **If GitHub refuses it** mek tries again when the program ends, and then leaves the run open to be run again, like any
  other failure of GitHub's.

simee's `scripts/ci/mek-check.sh ondevice-android` already reads `mek / ondevice-android` from mek's App id.

### A job that doesn't decide: `advisory`

*Built (owner, 2026-12-21).* A call with `advisory: true` runs and is shown like any other, but
`mek`'s verdict doesn't count it: a lane to learn from, such as the ignored tests beside the required ones.

```js
await Promise.all([
  test({ partition: "1/2" }), test({ partition: "2/2" }),
  test({ ignored: "only", advisory: true }), // its failure leaves `mek` green
]);
```

- **An option, as `when` is.** Every function's options are one object, and `when` already says something about the
  job rather than the tool, so `advisory` sits beside it: true or false, refused otherwise; `plan` doesn't take it.
- **Its failure** is in `mek`'s table as `advisory: failed`, folded below the required jobs rather than opened as
  the reason, and the title counts it (`Passed, 1 advisory job failed`). Its own check (`Advisory: …` in mek's
  app and API, or `mek / <report>` with a `report`) is `neutral`, never `failure`.
- **Its pass** counts nowhere in the verdict: a program whose only jobs are advisory called for nothing, and is red.
  The pass is recorded and reused.
- **Recorded and reused as any job.** Its answer is in the store, and the store, which gives every verdict, leaves it
  out of the run's (`mek_runs::is_advisory`: the flag is in the stored arguments, so no column). `advisory` isn't
  one of the job's inputs: the same call made required reuses an advisory pass, and only a pass is reused.
- **The verdict waits for it.** `mek` is posted once, when the program ends (one write per commit), and the job runs
  beside the required ones, so it adds only what it takes beyond the slowest of them. Posting before it ends would
  need a second write and a check that changes after it was final; a job the program doesn't wait for is cancelled
  at the end, as any. A repository that wants it sooner names a `report`.
- **The job's name** in mek's API has the option in it (`test [{"advisory":true,…}]`): an advisory call and the same
  call without it are two jobs. The check's table and the app leave it out of the name and say `advisory` beside it.

The build options of `lint`, `docs` and `check`, most of them also `test`'s, are what auto-mobile-oss/simee's Linux jobs
pass cargo (#163):

- `features`: `"all"`, or a list of features, each `feature` or `package/feature`. `noDefaultFeatures`: true or false.
- `packages`: package names; none is the workspace.
- `profile`: a cargo profile by name, such as `"ci"`.
- `target`: `x86_64-unknown-linux-gnu` (the default), `aarch64-apple-darwin`, `aarch64-unknown-linux-gnu` (C with the
  image's cross gcc), `x86_64-pc-windows-msvc` (`cargo xwin`, pinned in mek's image; its MSVC SDK is downloaded in
  `prepare` and kept by a warm slot, and choosing the target accepts its license; `xwin: false` below) or `wasm32-unknown-unknown`. A target other than the machine's is linted, documented and
  checked, never linked or run.
- `xwin`: `false`, with Windows' target only, runs plain cargo: no cargo-xwin, and none of Microsoft's headers and
  libraries. A lint or check links nothing, so that works where no dependency compiles C for the target. Not `rustdoc`'s.
- `cfg`: names for `--cfg`, on the rustflags of what the call builds (below), such as `simee_no_apple_sdk`.
- `env`: the build's environment, by name, such as `LIBSQLITE3_SYS_USE_PKG_CONFIG`. No `CARGO*`, `RUSTC*`,
  `RUSTFLAGS`, `PATH`, `HOME` or `LD_PRELOAD`, and no value with `://`.
- `incremental`: true or false sets `CARGO_INCREMENTAL` to 1 or 0, which wins over the profile's own; also `test`'s,
  `coverage`'s and `features`'. By default it is on where the job's target directory is kept (a warm slot, a runner's
  slot, a box) and left to the profile on a clean machine, where the state would be thrown away
  ([machines.md](machines.md#warm-slots)).
- `workspace`: the directory of another workspace in the repository, such as `desktop`; the root's by default.

### Does the release build still work

*Built (#467), but for the build with LTO.* What a merge breaks in a release build alone is nearly always a compile error:
an item under `cfg(debug_assertions)` used outside it, a feature that only a debug build has. Finding it needs no LTO.

```js
await releaseCheck({
  package: "app",
  features: ["desktop"],
  checks: ["test(no_debug_symbols)", "test(starts_and_exits)"],
  when: change.push === true, // after each merge only; without it, on each pull request too
});
```

- **The build** is `cargo build --bins` of the package under a profile of mek's own that inherits `profile`, with LTO off,
  256 codegen units and incremental. All else is as the repository's profile says: its `cfg`s, `strip`, `panic`.
- **`checks`** is 1 to 16 nextest filtersets over the package's tests, each a run of its own on that profile, where
  `CARGO_BIN_EXE_<name>` is the binary. One that matches no test fails, as does a package with no binary with these
  features. Without `checks` the build alone is checked, and the check says that nothing ran the binary. cargo may turn on
  more features for a test build (a dev-dependency's), so the binary that the tests start can have more than the one built first, which is the one measured.
- **On main** it runs in [main's own run](#mains-own-run) after each merge, as its sizes are what pull requests are
  compared with. That run posts no check: a failure there is in the store and the app, and doesn't turn a commit red.
- **The size** is beside main's own run's of the same build (the same options but `checks`): at the commit that the change is merged into,
  or else of the newest of the repository's last 50 runs that is main's. The check names the commit, or says there is none. Less than 0.05
  MiB is no change, as a binary holds paths that differ from machine to machine. It is not the size that ships, which LTO
  makes smaller, and it decides nothing: main's job uses a warm slot like a pull request's, so what a pull request left
  there could be in main's figure.
- **What the check says:** `Passed: app is 62.0 MiB, 2.0 MiB more than on main`, `The release build failed`, `Check 2 of 3
  failed on the release build` or `Check 2 of 3 matched no test`, then the job's log.
- **Where it builds, and the room it takes:** [machines.md](machines.md#warm-slots), "Release check".
- **Not built:** the profile as written, LTO on, apart from merges. mek starts no run on a schedule or for a tag.

### Are a change's migrations safe

*Built (#570).* `pgmigLint({ dir: "db/migrations", when: changed })` runs `pgmig migrate lint` on a machine, never in mek's
own process: pgmig runs the change's SQL in the Postgres model in its binary. That model's `COPY` reads and writes
the files the process can, and it has no limit of its own.

- **Red:** a `-- pgmig:nolint` that the base doesn't allow (below); a finding at `error`, by default a table that the change drops, an edit to a merged migration, and a new one that
  sorts before a merged one; a merged migration that is gone, renamed ones included; and a migration that can't be run. The check's title says which, with file and line, and the
  log has pgmig's words, without control characters. A `dir` that isn't there, or has no `.sql` file but
  `.down.sql`, is refused. pgmig ignores the `.down.sql` beside an `.up.sql`.
- **A warning:** a finding at `warn`, and a `.sql` file, in any case, that pgmig passes over: `.1_a.sql`, `1_a.SQL`, a
  `.down.sql` with no `.up.sql` or `.sql` of its name, and any in a subdirectory of `dir`. With one, the title starts
  `Passed with warnings`.
- **What is compared.** A machine has the merge's files and nothing of the base. mek reads both trees and sends the names
  of the migrations that are new, edited and gone, with the base's `pgmig.toml` and the git id of each of the merge's. The tool lints exactly those files: one that is missing,
  another or has other bytes fails. It makes a repository of its own
  whose one commit has the base's names, as pgmig 0.2.1 tells new from merged with git and reads of the base only names and
  which files differ. So the levels are the base's: a change can't turn a rule off for itself in `pgmig.toml`. An invalid
  `pgmig.toml` at the base fails every call until it is fixed.
- **`-- pgmig:nolint` is refused.** A new or edited migration with the words `pgmig:nolint` fails, unless the base branch's
  `pgmig.toml` allows it with pgmig's own `force` setting:

  ```toml
  [lint.rules]
  "*" = { force = false }
  ```

  pgmig takes that line as it takes no line at all, so it is a permission for mek alone. Only `force = false` on `"*"` counts:
  a missing or unreadable file, another key or an `[env]` section allows nothing. A rule that the base forces (`force = true`)
  stays forced. The change's own `pgmig.toml` is never asked. Where it is allowed, the title of a check that passes says how
  many of the new and edited migrations have one, with a warning or without.
- **What a hostile migration can do.** It runs as the job's user on a machine with no other job, without network. It can read what that
  user can (the change's own files, `/etc/passwd`) and show it in the log, and write files up to 64 MiB each. It finds no secret: pgmig's
  environment is `PATH` and two settings of git's, and the job's tokens are in the environment of `mek job`, which is root's. It can't
  write itself a pass: only one whole report that agrees with pgmig's exit code counts, and a pass whose log lost its end, where its warnings are, fails. pgmig is stopped after 10 minutes, and may
  map 4 GiB. A fork's pull request gets no machine.
- **Inputs:** the blob ids of the migrations in `dir`, and of the `.sql` files pgmig passes over, at the base and at the merge, the base's `pgmig.toml`, the pinned tools, and the versions of the function's
  own rules and of those by which a machine gets its files ([machines.md](machines.md#the-commits-own-files)).
  An answer counts again for the same pull request alone, as any machine's.
- **Not covered:** rows, triggers, grants and locks that block a busy table ([ci.md](ci.md), "Migrations", has pgmig's limits).

### `clippy()`

`lint()` is one command: simee's pull requests ran it six times, each on its own target directory and each over the
whole workspace, so a change to one crate built every dependency again per target and linted every crate in each.
`clippy({ sets, packages })` is one job for all of them (#341):

```js
await clippy({
  when: p.linux.run && p.reach.crates.length > 0, // an empty `packages` is refused, not taken for a pass
  packages: p.reach.crates, // the crates the change reaches: `plan({ reach: true })`
  sets: [
    { name: "linux", profile: "ci" },
    { name: "codecs", profile: "ci", features: codecs },
    { name: "mac", profile: "ci", target: "aarch64-apple-darwin", noDefaultFeatures: true, cfg: ["simee_no_apple_sdk"] },
    { name: "windows", profile: "ci", target: "x86_64-pc-windows-msvc", noDefaultFeatures: true },
  ],
});
```

A set takes `lint`'s options (`features`, `noDefaultFeatures`, `profile`, `target`, `xwin`, `cfg`, `env`, `workspace`) and a `name`,
which diagnostics carry (`= mek: in crate `x`, set `mac` (aarch64-apple-darwin, ...)` after clippy's own text). `exhaustive:
true` lints every crate in that set. `packages` is the crates to lint; without it, the workspace's. An empty list is refused
unless `when` is false, and a name that is in no set's workspace exits 2: a crate nothing linted is never a pass. A set's
`env` is the set's own, so two sets can differ in it.

What it does, in `mek tool clippy` on one machine and one target directory:

- **Keys.** For each set, cargo's unit graph (`--unit-graph`, compiles nothing) gives every unit below a crate: each
  dependency's version, features, profile and target. A crate's key is that graph, every file in the directory of the crate
  and of each path dependency below it, `Cargo.lock`'s commit or checksum of every other dependency, rustc's and clippy's
  version, `Cargo.toml`, `rust-toolchain` and `.cargo/config.toml` of the workspace and every directory above it, every
  `clippy.toml` and `.clippy.toml` from the crate's directory (and `CLIPPY_CONF_DIR`) up, and the variables that configure
  cargo, rustc and clippy.
- **What can't be proved unchanged is linted.** A crate above a build script or a procedural macro of the repository has no
  stamp, as these can read anything; nor has one above a vendored dependency, one whose lints include clippy's `cargo`
  group, or any when a cargo configuration file includes another. A lint can also read what no key holds: `#[path]`,
  `include!` or a macro that names a file outside the package, or `env!` of a variable of the machine. rustc lists every file
  and variable it read (its dep-info), so after a pass the tool compares that list with what it hashed, for the crate and
  every path dependency; on any difference there is no stamp, and no other set is answered from that lint. It prints
  `linted every time:` and the reason. A scan of the source for such names would miss a path that a macro puts together.
  Not seen: what a downloaded dependency's build script or procedural macro reads from the machine without telling rustc.
- **One lint per key.** The sets run in order; a crate is linted in the first set that gives it its key and skipped in the
  later sets that give it the same, and not at all when a stamp (a file named by the key, in the warm slot's `CARGO_HOME`)
  says it passed with this key. A stamp is written only when the set's whole clippy passed, so a failure is never reused,
  and only for a crate whose key, made again from the files after cargo ran, is the one linted: a file edited meanwhile
  means no stamp. A directory keeps at most 10,000 stamps, the ones used longest ago go first (a stamp that answers is
  written again, so its modification time says when).
  The sets share one target directory, so a unit that two graphs have in common is built once.
- **A set's `cfg` always reaches cargo.** cargo takes a unit's rustflags from the first of `CARGO_ENCODED_RUSTFLAGS`,
  `RUSTFLAGS`, the joined `target.<triple>.rustflags` and `target.'cfg(..)'.rustflags` that match (when the join isn't
  empty: `[]` counts as not set) and `build.rustflags`, never two. So the names go in `target.<triple>.rustflags` for
  each triple cargo will build for (`--target`, else `build.target`, one name or a list, which `CARGO_BUILD_TARGET` joins when it is a list and replaces when it is a string, else the
  host's), and `build.rustflags` goes in with them when the triple has no flags of its own, as the entry now shadows it.
  The tool works from an allow-list (the module comment of `cfgflags.rs`): every way cargo lets a call set rustflags or
  choose a target is either read (`build.target` as a string or list with `CARGO_BUILD_TARGET`, `host-tuple` for the machine's
  own, `build.rustflags`, `target.<triple>.rustflags`, `target.'cfg(..)'.rustflags`) or exits 2 and lints nothing:
  `RUSTFLAGS` or `CARGO_ENCODED_RUSTFLAGS` present at all, even empty; `CARGO_BUILD_RUSTFLAGS` or
  `CARGO_TARGET_<TRIPLE>_RUSTFLAGS` not empty; `host`, `target-applies-to-host`, `profile.<name>.rustflags` and the
  matching `[unstable]` keys; a rustflags of another shape; a target that is a path; a `--config`, `-Z` or other
  `--target` in the command; a `target.'cfg(..)'.rustflags` of the repository where `build.rustflags` is set and the
  triple has none (whether `build.rustflags` applies depends on the cfg, which mek doesn't evaluate). `lint`, `check`,
  `docs` and `rustdoc` with a `cfg` run through `mek tool with-cfg`, the same rule, tested against cargo for each way of
  configuring rustflags. Not seen: what a program in the command does to its own environment (`cargo xwin` sets rustflags
  for the Windows target), so a `cfg` on that target is as checked as that program lets it be.
- **Every target is linted.** The key always holds the target, so no crate is answered on one target from its lint on
  another. Source that names no platform can still differ: `PathBuf` is larger on Windows, so `result_large_err` can fail
  there and pass on macOS. A set without a `target`, as `linux` above, shares no key with one that names the machine's own:
  cargo plans the two differently.
- **A cfg or variable only where it can't differ.** Sets with the same target share a crate's key across their `--cfg` names
  and environments when the crate surely can't tell them apart: it and everything below it are packages of the repository
  with no build script, whose files nowhere name a cfg or variable of the set. A crate with a downloaded dependency is linted
  for each, and so is every crate when cargo's configuration has `rustflags`.
- **Features.** A crate whose unit graph is the same with and without a feature set is linted once, by the same rule. The
  default run is not redundant beside the codec run in general: features add code, and a lint can be in the code the
  default run compiles and not in the codec run's (an import only a feature uses, `cfg(not(feature = ...))`). What is
  provably redundant is a crate with the same units in both. On simee (4e5dbd7, a 4-core VM, 2026-12-19; the two sets of
  its `ci.yml`), 43 of 53 crates have the same key: `mek tool clippy` names each `same inputs as in set linux`. The other 10
  differ, and 4 of them (`simee-api`, `simee-api-stream`, `simee-camera`, `simee-mcp`) have `cfg(not(feature = ...))`
  code that only the default run compiles: `grep -rnE 'not\((any\(|all\()?feature' <crate>`.
- **Diagnostics** are clippy's own, as `cargo clippy --message-format=json` renders them, with the crate and the set named.

Exit codes are the other tools': 0 passed, 1 a lint failed, 2 couldn't check (a graph or a toolchain is missing).

`clippy()` is only the call: its `sets` and `packages` options and the stamp keys name targets, features, cfgs and crates,
not clippy's flags. `mek tool clippy` is the one place that runs real clippy, so a standalone replacement (tinkworks/mek#351,
#352, #353; its own repository, by the owner's decision of 2026-12-19) can take its place without changing a pipeline. The
key holds the toolchain's and clippy's version, so a replacement's own version starts the stamps over.

A function that needs more than one command runs `mek tool` on the machine, mek's own code (`apps/mek/src/cmd/tool.rs`),
never a script of the repository's. Each function's command is built from its options in `crates/mek-github/src/commands.rs`.

Every option is one of the job's inputs, and none is a command, a URL or a version: a name with spaces, quotes or `=`,
a path with `..` and a target not in the list are refused.

"The toolchain" is the one `rust-toolchain.toml` pins; every other tool is mek's. A machine runs mek's
own image, so it has the same tools as the server. ci-setup gets the code, the toolchain and the cache
ready.
one-unit isn't a function of its own: `plan({ reach: true })` asks its library which crates a change reaches,
from the workspace's `Cargo.toml` files and `Cargo.lock` with no checkout, and a path that `nothing` covers reaches
none. It answers wider than a checkout would, never narrower: every edge of `Cargo.lock` counts, dev-dependencies
too, and a changed file in no crate that no package reads, the root `Cargo.toml` or what configures several crates
reaches every crate. A package's `reads` in `[package.metadata.one-unit]` count too (one-unit's `reach_reading`, which
gets each package's manifest): a changed file that the list names, or that is below a directory it names, reaches that
package, as `one-unit affected` does with a checkout. The one way it answers narrower: with no checkout it doesn't
follow a link that the list names, so a change to the file the link points at doesn't reach the package. A manifest
whose list one-unit can't read (another key in that table, the table written inline or as dotted keys, an escape in a
string) or can't place (an absolute path, one that leaves the repository, a glob), and any manifest with whitespace
other than a space, a tab or `\n` (`\r\n` line ends), with a list or not, answers every crate and says which package's. The
same call answers which crates can behave differently on macOS than on Linux (`reach.platforms.macos`, #232), so a
repository needs no hand-kept list of the crates to test on a Mac: one-unit scans every Rust, C and C++ file of the
workspace's crates for cfgs that differ, target-specific dependencies, build scripts that read the target and the
crates that use those, read from mek's mirror (never file by file through GitHub's API; without a mirror it answers
every crate). On simee's 1,613 Rust files (34.5 MB) that is about 0.3 s of reading and 0.13 s of scanning (a 4-core
Linux VM, 2026-12-19, `git cat-file --batch` and one-unit's `platforms` in a release build). mek also uses one-unit
after main goes red, to find the merge that broke a test.

mek reads a repository's TOML up to 512 KiB a file, 64 keys and brackets inside each other, and a number of keys and values over ten
times what the largest manifest of ours has (`repo_toml.rs`). Over that `repoRules()`, `nagz()` and `release()` fail and say so, and `reach` answers
every crate, as it does past 300 manifests, 2 MiB of them or 10 s, or with a `Cargo.lock` over 2 MiB or 65,536 lines. When a manifest isn't read
and `Cargo.lock` doesn't name every crate, `plan` has no answer and fails.

There is no function that runs the repository's own code besides its tests and `shellTest`'s scripts, which could download a tool:
that is one reason why [jobs have no network](#what-a-job-can-touch). A function refuses an option it doesn't
have and a `verify` without a known `check`.

## What `ci.yml` still does

It keeps `pull_request` for forks, but that also starts it for every pull request from a branch. There
its work would be a duplicate: of mek's, or at the limit of the run that mek starts. So it runs for a
fork's pull request, for a push to main and when it is started (`workflow_dispatch`), by mek or by hand.
For a branch's pull request each of its jobs is skipped:

```yaml
if: github.event_name != 'pull_request' || github.event.pull_request.head.repo.full_name != github.repository
```

**A skipped job passes a required check.** GitHub reports it as a success, so with `ci` required this
condition alone would let every branch merge unchecked. That is why `mek` becomes the required check
first, and the order is fixed, for each repository:

1. `ci.yml` runs everything, `ci` is required, and `mek` is posted beside it until both always agree.
2. The ruleset requires `mek` too, with mek's App as the only source, so that no workflow can post one.
3. `ci` stops being required. It still runs everything.
4. Only then does `ci.yml` get the condition.

From then on `mek` is red or missing until mek has an answer, and both block the merge. It takes the
answer of `ci` only from a fork's own run for that commit, or from the run that mek started for this pull
request, and only if `ci` ran and passed: skipped, cancelled or missing isn't passed. When main moves, a
fork's answer stays until its next push: mek doesn't start a run with a fork's code.

**Going back** isn't just the opposite order. Commits pushed in the meantime have a skipped `ci`, which
GitHub counts as passed: without `mek` as the required check, a pull request that `mek` refused could
merge. So `mek` stops being required last:

1. Take the condition out of `ci.yml`, and require `ci` beside `mek`.
2. Run `ci` again on every open pull request: close and reopen it, or push. "Re-run" isn't enough, because
   it [uses the old commit](https://docs.github.com/en/actions/how-tos/manage-workflow-runs/re-run-workflows-and-jobs)
   and so the old `ci.yml`. A pull request with a conflict gets no run: it stays closed until that is solved.
3. When the newest `ci` of each open one has run and wasn't skipped, stop requiring `mek`.

When mek is down, `mek` is missing and nothing merges by accident. The owner can start `ci.yml` by hand,
read its result and merge past the rule.

In a started run `ci.yml` skips its job `semver`, and `ci` is green without it. That has to change, or
`publicApi` has no answer at the limit.

## What a job can touch

**Files.** One list does two things: it is the job's inputs, and only the files on it are put on the disk
for the job. A read that nobody declared then fails on the pull request, instead of serving an old answer
later. In 17 of 40 changes to rust-build, inputs taken from the crates alone missed a file that a test
reads ([K7](https://github.com/tinkworks/rust-build/blob/main/docs/benchmarks.md)). A script that calls `git`
declares everything, and the commit. A file's mode and kind count too. What changes outside the repository has to be
an input as well: the day's advisories for `dependencyPolicy`, the crate's newest release for `publicApi`. Some
inputs stay hidden: time, chance, the machine, and a test that skips itself when a file is missing.

**Network.** mek's program on the machine keeps it, for the code, the crates and the reports. Each job runs
as another user, not root, in a Linux network namespace with only localhost. Fly's API on the machine is a
socket file, `/.fly/api`, which that doesn't cover: the job's user must not be able to open it. At first mek
just records what all this would refuse. A test job tries the internet, Fly's private network and that file,
and must reach none.

Fly's [network policies](https://docs.fly.io/machines/guides-examples/network-policies.md) can't do this: a
changed one works only after a restart, which resets the disk, and they choose ports, not addresses.

### What `shellLint` reads

`shellLint`'s inputs are the merge's files but those with an ending on a closed list (`LEFT_OUT` in
`crates/mek-core/src/shell_inputs.rs`: `rs`, `md`, `json`, `png` and other code, data and documents). Any other ending,
and none, is an input, so a kind of file nobody thought of runs the lint again. On simee's last 200 merges into main
(d31b6bf, 2026-12-29, `git diff --name-only` of each against the list), 119 changed no input.

A pass can't have come from a file on that list, because the tools don't have it: `mek tool shell-lint` runs them in a copy of
the tree without those files, and mek and the tool take the list from the same code. That covers what no list of file
names could: shellcheck opens what a script sources (`external-sources=true`, and in actionlint always), whatever its
name. A script that sources, say, a `.json` file fails with SC1091 (in a workflow's `run:` actionlint hides that one).

Every file is an input, and the tools get the whole tree, where the repository's configuration may send a tool to a file on
the list: yamllint's sets `yaml-files`, extends a file, names one with such an ending or has a backslash, or a link has a
name that a tool opens by itself (`*.yml`, `*.yaml`, one that starts with a dot, `shellcheckrc`). With `on` every file is
an input too: a runner's `mek job` can be of another version.

Not covered: a script or a link that spells out the path of the machine's checkout (`/work/src/...`) reads past the copy.

## Who may write the cache

A machine runs dependencies that nobody here wrote, and they could leave a bad file in a cache.

- **Files,** compiled or downloaded: only a run of main writes main's level. A pull request reads that,
  and writes a level of its own that nobody else reads and that goes when it closes. The key has the level
  from the start.
- **Files mek's own tools download,** such as cargo-xwin's Windows SDK (`cargo xwin cache xwin`, 1,064 s on a
  machine without it, simee 2026-12-19): the same rule as any file. They were once a `shared` level that every run read
  and wrote (2026-12-19, to make a pull request's first push fast). It held what a pull request could have written: a
  job restores nothing into a slot's `~/.cache` that its own earlier job didn't leave, and a pull request's
  `.cargo/config.toml` is read by the `cargo xwin` that downloads. So nothing a pull request could have written may
  reach a level that every run reads (2026-12-20, [#506](https://github.com/tinkworks/mek/issues/506)): a pull
  request's job reads its own level and then main's, and writes its own. The cost is that a pull request's first
  push downloads the SDK until a run of main has saved it, once for each key.
- **Answers from a machine:** only main's are shared. One from a pull request's machine is for that pull
  request only, whether the job has ended or another run waits for it, and for the layer above it in a stack
  whose files have its newest commit in them, from runs of that commit (owner, 2026-12-19; [stacks.md](stacks.md)):
  that layer runs all of its code anyway.
- **Answers from a merge group's machine:** the group's own, in a scope that no run of another scope reads, main's
  included: the group may never land, and a fork's pull request with the same files must not take what it made.
  A machine starts for a group only when it is one of the repository's own pull requests alone, as GitHub says, and
  mek's newest finished run of that pull request's newest commit passed, on files that are GitHub's merge of it and have the group's
  tree (owner, 2026-12-20). The same code as the pull request passed with is instant: the group takes each passed
  answer that run's machine made, for the same call and the same inputs, and for a call with no named inputs. Not
  `actions()` (it names the merge commit), a job that reads git, nor what names the commit or the base (`plan`,
  `repoRules`, `lockRules`: they need no machine). The proof is mek's record of the run, not what GitHub shows now.
  Rules, and each case of them: `crates/mek-github/src/group.rs`.

That is because a job's inputs don't tell everything that its answer came from. All jobs of a run use one
machine, so a bad dependency of one can leave a file that the next one uses, and that one's inputs don't name
the dependency. A pull request's own level carries such a file to its next run too. A copy of main's level for
each job would close the first way, but not a process left behind, a shared directory or the second way.
This rule needs none of that to be right. What mek answers itself, without a machine, is shared by everyone.

It costs one run of main for each merge, or for each stack that `mek pr land` lands ([stacks.md](stacks.md)). At about 30 seconds on 8 CPUs that is 0.3 cents, an estimate from
Fly's price until it is measured. Other pull requests get main's answers once that run is done, not before. And
a forged answer still counts in its own pull request: that run of main is what shows it.

### Main's own run

A push to the default branch runs the repository's pipeline as a run of `Scope::Main` (built, #475). A merge group's
run is not main's: it has `Scope::Group`, so what its machine made is not main's, though main's new commit may be the
group's own (GitHub's documentation doesn't say, so mek doesn't rely on either) and both can be about the same files.
The push's run says which it is (`mek_runs::PUSH_ROUND`) and is never taken for the group's. A merge group has a machine
only as the rule above says, and writes nothing to main's level.

- **Which commit.** The webhook is a hint, and only for a push to the branch the event names as the default. mek
  asks GitHub for the default branch and its newest commit, and runs the pipeline file at that commit. A push to
  another branch only brings the git mirror up to date.
- **One at a time.** A repository has one run of main at a time. A push that arrives while one waits is the same
  waiting run, which reads the branch when it starts; pushes that arrive during a run are one more run after it,
  not one each. A run in progress isn't cancelled. A start of mek that finds one open continues it if the branch
  is still at its commit, and ends it if the branch has moved on, in which case the newest commit is run.
  Nothing asks the database on a timer for this.
- **What runs.** Only the calls that write something a pull request reads: today `bazel()`, whose fetch cache
  goes to main's level, a function whose command keeps files in the fetch cache (cargo-xwin's SDK in `lint` for
  Windows, whose files go to main's level like `bazel()`'s), and `shellLint()`, also inside `together`, whose answer
  every pull request with the same [inputs](#what-shelllint-reads) takes. The rule above is as it was: that answer is
  main's own, from a machine that took no warm slot and ran nothing of the repository's code, a pull request's answer
  still reaches no other, and main's run doesn't take one. It starts a machine only when no run of main has passed with
  these inputs. And `releaseCheck()`, at each push, whose sizes a pull request's are compared with. Once a week also a `test()` with `partition` and `archive: true`, to record how long each test takes, by which
  pull requests' shares are split ([machines.md](machines.md#split-by-recorded-time)). For a repository whose [crates are kept](machines.md#crates-and-git-dependencies), also the first call that fetches each workspace's
  crates, when `Cargo.lock` isn't the one they were kept for. For one whose [compiled dependencies are tried](machines.md#compiled-dependencies), also a job that only compiles them. The other quick checks stay out: they have every file as an input, so no pull request could take the answer. The action results `bazel()` would upload to grotz (#269) and a copy of
  main's target directory for a slot (#405) are not built; `writes_for_pulls` in `crates/mek-github/src/pipeline.rs`
  is where each is added, and `bazel()`'s remote cache is where #269 turns on uploads for a run of main.
- **What every other call returns there.** The answer of a call whose `when` is false: `{ skipped: true, conclusion:
  "neutral", title: "Skipped" }`, outcome `skipped`, and no machine, no workflow and no read. A pipeline written for
  pull requests so goes on to its end. `plan` is the one call that isn't left out, as it gates the others: it
  answers as if every file had changed, so each `when` that depends on it opens. A program that reads more of a
  skipped call's value than that sees it missing; such a pipeline guards with `when`, as it does for a call
  skipped on a pull request. (A choice, 2026-12-20: skipping with this shape, over a failed call that makes the run
  red, which a pull request's pipeline would turn into noise, and over running everything, which is what `ci.yml`
  does on GitHub's runners; the owner may override.)
- **No check.** The run is no verdict on the commit: `ci.yml` is, and nothing about it changes. mek posts no `mek` check, nor
  any job's `report` check, on main's commit, so nothing is red for a job that was left out on purpose. The run
  and its jobs are in the store and the app.
- **A warm slot is not trusted.** `bazel()` runs on a slot that pull requests' jobs use too, and the slot's volume is
  writable by the `job` user and outlives its job. What one leaves there must not reach main's level, which every pull
  request restores. So a job that writes main's level (`Cache::clean`) is given a list of what it may use, not of what
  to drop: the image's `PATH`, `CARGO_HOME` (in its home) and `RUSTUP_HOME`; a source unpacked into a new empty `src`
  (never the slot's kept checkout, where git looks only at a file's size and time, not its contents, so a changed file with both put back survives); a new `home`, with
  `TMPDIR` in it; and of the volume only `~/.cache`, emptied first for its room (and a failure to empty it fails the
  job). It ends the `job` user's processes first and empties the fetch phase's scratch. Then it restores main's level,
  or fetches anew, and saves when no level had the key. `drop_kept` in `apps/mek/src/cmd/job.rs` lists each path and
  variable such a job reads before it saves and who can write it. A Fly machine's own disk is reset at each start, so
  the volume is the only state that outlives a job there.
  The cost: the slot's warm Bazel output base goes with each push of main, so the next pull request on that slot
  restores main's cache and analyses again, and the slot's cargo and checkout stay for the jobs that may use them. A
  slot only main uses would keep it and cost a volume, a machine's start-up and a place in the pool more; not
  chosen. A function whose command keeps files in the fetch cache (cargo-xwin's SDK in `lint` for Windows) is made
  clean the same way: its job in main's run starts with an empty `~/.cache` and restores main's level or downloads,
  so what is saved is what mek's own tool fetched. Main's run leaves out a call with `on: "mac"`: main's level is
  written from mek's own machines only. The alternatives, judged by "nothing a pull request could have
  written may reach main's level": checking the files against a pinned SHA-256 before the save can't be done, as
  mek pins none of the SDK's files (`cargo xwin cache xwin` takes what Microsoft's manifest names that day), so it
  would only check that a file is there; giving the job a clean machine instead of a slot holds as well, but
  needs the pool chosen by the kind of run and gains nothing the first doesn't.
  The cost, from [machines.md](machines.md#warm-slots): the job has no slot's checkout or target directory, so it
  builds as a clean machine does, which was 91 s of clippy for Linux against 0.61 s on a warm slot (simee#4427; the
  Windows lint wasn't measured); and the slot's `~/.cache` is emptied, so the next pull request on it restores the SDK
  from main's level where it found it on the slot's volume (the SDK's packed size, and so that time, isn't measured).
  Main's run pays both, and nothing waits for it but a pull request's first push. The first run of main for a key also
  downloads the SDK (1,064 s). Objects the `shared` level left in the bucket are never read now, and are kept
  (`fetch/<repository>/shared/`; owner, 2026-12-20).
  When main's level has the key already the call is answered as skipped and no machine starts (#493): mek asks the
  store for the cache's manifest, which a save writes last, and whether each part it names is there. A part that is
  gone, or a store that can't say, means the job runs. On simee 136 of these jobs in 21 hours restored the same SDK, linted for
  about 85 s and saved nothing (mek's database, 2026-12-26).
- **The checks API.** `/commits/{sha}/check-runs` and `/status` leave out a run of main's push, so they never say
  `mek: success` for a commit from a run that skipped the tests, nor hide a merge group's verdict on the same
  commit. `/runs/` labels it "main, cache only".
- **The limit.** Booked like any other job. When the booking is refused at the limit the run ends without an
  answer, and nothing is started on GitHub's runners for it: a call to `actions()` is among those left out. A limit
  that only warns (`owner=cents:warn`, above) books on, as it does for every job.
- **Not built:** reuse is checked daily by a run of main from an empty cache (#48) and the map of tests (#406).

## Machines prepared ahead

A disk does at most [64 MiB/s](https://docs.fly.io/volumes/overview.md) with 2 or 4 CPUs and 128 with 8, so
downloading Rust and unpacking a cache while someone waits is slow. mek keeps one or two stopped machines and
starts one for a push. Fly resets the disk to the image at each start: every run begins clean, and what is
prepared has to be in the image. That is the toolchain, the crates and main's compiled dependencies, so a
new image is needed when those change, not after every merge.

The stock owns them: each has a row in Postgres with its image and the price of its disk. A run that takes one
becomes its owner in the same transaction that books the money, before the machine starts. It serves one run
and is then removed, and mek prepares another. One with an old image loses its row, and so is removed too.

A CPU costs the same in every size, by the second. A job that spreads over 8 CPUs costs what it costs on 2
and ends sooner, so its run time chooses the size. Two stopped machines with 5 GB each cost $1.50 a month.

## No machine lost or doubled

mek can stop between "Fly made it" and "mek knows it". So it writes the intention to Postgres first: the
owner, the machine and the money booked. Then it creates the machine, with that intention's id in its
metadata, `auto_destroy` on and `restart` set to `no`, because Fly starts a failed one again otherwise. Then
it writes down Fly's id.

After a restart, and before it tries again, mek asks Fly for machines with that id. Names don't help: Fly's
[documentation](https://docs.fly.io/machines/api/machines-resource) calls a machine's name unique, its
[API file](https://docs.fly.io/api/machines/openapi.json) says it needn't be, and mek relies on neither. A
request that timed out can still make a machine later. So trying again is a new intention, the old one owns
nothing from then on, and the sweep removes what it made. A model test stops mek at every point.

### The sweep

A machine can be left working for nobody: a push replaced its commit while mek restarted, or a rolled-back mek
doesn't know the id a newer one gave its booking. It ends at its time limit, but until then it costs, and its
booking stays open at the most it could cost. So `mek serve` sweeps at its start, once it has taken over the runs
that were open (`mek_machines::sweep`, #505). It asks the provider for its machines, then the database for the open
bookings and the runs they are for, in that order: a machine on the list was booked before the list was made.

**A machine may be stopped only when mek knows that nobody waits for it**, in one of two ways:

- Its booking is open, and the run its job belongs to has ended. A run that has ended never opens again.
- Its booking is closed: its job was settled, but the stop failed.

Then mek stops it, waits until the provider says it has stopped, and closes the booking at what that job cost. A
booking whose machine has ended by itself is closed the same way, with nothing to stop.

**Protected**, and left as they are:

| Machine | How mek knows |
| --- | --- |
| of a run this mek took over | the run is open in the database |
| that another mek waits for, while two run side by side | the same: its run is open, whichever mek has it |
| that this mek waits for | its job is on this mek's board; if its run has ended and wasn't main's, the job is told to end ([above](#when-nobody-waits-for-a-run)) |
| booked, but on no list yet | its run is open; or it ended less than 15 minutes ago, so the start may still be on its way |
| an idle warm slot or spare | it is stopped, and the sweep only stops what runs |
| a slot that has gone on to another job | its label names that job: mek reads it again just before the stop, and no job of this mek can start on that machine in between (another mek's can: see the limits below) |
| one mek didn't make | it has no `mek_job` label |

**When mek can't tell, it leaves the machine, and its booking, and logs why**: a label with no booking (a spare
being prepared, or a job this database never had), a booking for no known run (a box run, which only the mek that
started it follows; one that names no machine is closed like any other, 15 minutes after a sweep of this mek first
saw it), or a running slot or spare whose label is of a job nobody waits for, while a booking somebody waits for
has no machine yet (it could be that one's, its label not on yet). A booking left this way is closed by a later
start, once its machine has ended.

**No timer.** A run that was taken over protects its machines until it ends: a push that came meanwhile ends it at
once, else its pipeline does. If the sweep left a booking for such a run, mek sweeps again when that run ends, and
never after the last of them, but for one case: a booking whose machine may still be on its way is looked at again
when the next run of any kind ends, once the 15 minutes are over. What a failed sweep left, or a start since then
that got no clear answer, is looked at when the next run ends. A job's end can come after its run's: if its machine's stop
or its booking's settling failed, a sweep follows at once. So it does when a run is ended because nobody waits for it, as
after a newer push. An idle mek asks nothing. The sweep runs beside the
first pull requests, so the start doesn't wait for it. A call that fails is tried again a few times within seconds;
what still fails is logged and left for the next run's end or the next start.

**A booking closes once.** Whoever closes it first, the sweep or the job's own end, sets the cost, and both take it
from the provider. When the provider no longer knows the machine, or a slot has run another job since, the cost is
unknown: the booking closes at the most it could be, as it does for a job that mek takes over, so the limit holds.

**A booking closes at nothing only when no machine ever started for it**, which mek knows only from a start the
provider refused. A booking that names no machine proves nothing: mek may have died between the start and the write
of the machine's id. And a start that got no answer is no refusal, on a slot either. The sweep closes such a
booking at the cost of the machines that have its label: at once for one made for that job alone, 15 minutes after
its run ended for a slot or spare. If there is none by then, it closes at the most it could be, even if no machine
was ever made. An empty list is no proof: Fly lists deleted machines on request, and whole (its paging is opt-in),
but its documentation doesn't say for how long (read on 2026-12-20), and a slot or spare can be missing its label.

**One job holds one maximum at a time.** A job whose attempt got no answer is tried again under the same key. The
next attempt goes on with the open booking: it asks the provider for the booking's machines first, takes the report
of one that works for this job, and starts another only if none does. A slot can go on to another job between two
calls, so mek reads the machine's label and seat again before it takes it over, and before it stops a machine it took
over: one that works for another job by then is left alone, and one that is stopping isn't taken over. If mek can't
get the list, it starts nothing. The booking pays for every machine found for it. An attempt books anew in three cases: this mek runs a job
with that key already, the open booking is too small for the attempt, or the key's booking is closed.

**Limits:**

- Two meks side by side: the lock on a machine is within one process. Between this mek's last look at a slot and its
  stop, the other mek can start a job there, and that job is stopped. The look is the call right before the stop, so the
  gap is one call to Fly. Fly's lease on a machine might close it, at two more calls for each stop and with a start that
  has to handle a refusal; that was not built or tried. Production replaces its one Fly machine in place.
- A run stays open while GitHub doesn't say whether the App is still installed, until the next event or start. Its booking
  stays open too, at the most it could cost.
- A booking with no machine, or with a slot that can't be told yet, waits for the next run that ends after the 15
  minutes, or the next start. Until then it counts at the most it could cost, and after it too if no machine is found. So
  each job tried while Fly answers nothing costs its maximum once: 22 cents for 8 CPUs and 30 minutes.
- When a sweep first saw a booking of no known run is kept in memory only: a mek that starts again counts the 15 minutes
  anew.
- A slot whose start got no answer and whose label didn't go on either isn't found for its job. It ends by itself, and
  what it ran is not paid for if another attempt does the job.

## Work that isn't pushed

No machine judges changed Rust code in a second: rust-build's tests alone take about 4 on one that is always
warm, and all its jobs 11.4 ([L13, C21](https://github.com/tinkworks/rust-build/blob/main/docs/benchmarks.md)).
The answer has to exist before the push.

So the command line sends the change as a patch to a commit GitHub has. mek merges it into main and runs the
same pipeline; the push that follows has the same files and finds the answers, which are for that branch
only. mek ran them itself, so it trusts nobody's laptop. Only the owner can send one. It lists the files git
ignores or doesn't track, because if the push differs nothing is reused. It costs extra only for work that
is never pushed, and no machine waits for the next change.

**Built: what needs no machine (#45).** `mek daemon` sends the worktree's changes since the newest commit GitHub has
([cli.md](cli.md#before-the-push)). mek merges them into main's newest commit with git itself, in a repository of its
own beside the mirror (`mek_git::overlay`), and runs the pipeline of the result, told of no pull request
(`change.number` is null and `change.unpushed` is true). The run is the branch's (`unpushed/<number>`, a number made
from its name) and is named by the merge's commit, whose author and date are constants: the same files on the same main
are the same run. A worktree's newest files take the place of those still waiting. `lockRules`, `repoRules`, `nagz`,
`plan`, `release` and `a11yLint` run, and the push takes their passes because its inputs are the same. Machine
functions, `actions` and `provenance` are skipped. The run posts nothing, and it can't ask GitHub about its own
commits: GitHub would answer that they have no files, and a job could pass on that.

Not built: machine jobs on unpushed files (a machine fetches its source from GitHub, which doesn't have them), taking
their answers at the push, and judging waiting work again when main moves, which `repoRules` needs, since main's commit
is one of its inputs.

### Answers from the owner's machine

Where a repository's `trust` setting is `local` ([settings.md](settings.md)), `mek check` on the owner's machine
runs a pull request's jobs there, computes each job's inputs as mek does, and sends each answer signed as a
[reseetz](https://github.com/tinkworks/reseetz/blob/main/docs/check-receipt.md) check receipt (#46). mek keeps it
(`mek_runs::LocalAnswer`) for that pull request only, never main, and only a job that would need a machine takes it:
mek answers the others faster itself, and only one called after the answer came: one already waiting keeps its
machine. Its check says "reported from a local run". From a Mac, only functions whose answer is the same on every
system may count for a Linux job (owner, 2026-12-19); the pipeline marks which calls trust local answers by that rule
(`commands::NEUTRAL`). Those functions are named by every file of the merge (`shellLint` by
[fewer](#what-shelllint-reads)) and mek's version, with no machine as a fact, so the owner's machine computes the same inputs as mek does: `format` and the text and shell lints, not
`clippy`, tests or builds, whose Bazel actions are reused through grotz instead. The worker reads `trust` for each
pull request from the repository itself (`mek_github::trust`); a CR's own `Mek-Trust` trailer is not read there yet.
Receipts arrive on `POST /daemon/local/{owner}/{repo}/pulls/{number}` (`mek_server::local`), and count only when
signed by a key in `MEK_LOCAL_SIGNERS`, which signs the pull request's number too: the owner's own keys and one per
agent of theirs, each named, so the check says whose machine answered (owner, 2026-12-19; hosting.md). Removing a key
revokes its answers.

**A wrong one is taken back (#431).** Main's own run can't show that one is wrong: it leaves these jobs out, as they
write nothing that a pull request reads. So mek does each job that took a local answer itself, once the verdict is
posted (`mek-github/src/worker/local.rs`). The check is green at once, and the push waits for nothing: these runs go
after everything else in the queue, two at a time for a repository.

- **Every answer, not a share:** the jobs of one run share one machine, which the local answers had just saved. So a
  local answer saves the wait, and no longer the machine. An answer of mek's own is reused in the same pull request, so
  the same files are checked once. At the monthly limit no machine starts, and nothing is checked.
- **What contradicts:** mek's own run of the job, on the same inputs, ended by itself with a failing exit code. It may be
  this check, a merge group's run or another pull request's. A machine that broke, sent no report or was too slow, and a
  command that was killed or not found, is no answer about the files, and takes nothing back. Nor does a failure where a
  machine's own run has passed on these inputs, in any run of the repository: that pass confirmed the answer.
- **When it can't be checked,** the answer stays, and the run of the check says "Not checked" and why, in `/runs/` and in the
  app: GitHub or the store failed past the retries, no machine answered, too many checks waited, the files couldn't be listed, or mek's tools or the
  repository's `packages` changed since. Only the log says it when the store failed as that run was to be opened.
- **What is taken back:** each local answer that passed with these inputs in the repository, and each job that has one.
  Until a machine's own answer for these inputs passes, no other answer of the same signer for them counts. Its answers
  for other inputs do, and so does another signer's for these. mek never revokes a key: `/runs/` shows an admin for how
  many inputs each signer was contradicted.
- **What the pull request shows:** `mek` says "Running again", then the verdict of a new round, in which mek does the job
  itself. The job says whose answer was taken back. A job that isn't deterministic may pass there: then the check is
  green again, and the signer's answers count again.
- **After a newer push,** the old commit keeps its check. A newer run that took the same answer is judged again.
- **After a merge,** mek undoes nothing. The pull request's commit gets a red `mek`, "Taken back after the pull request
  was closed", which names the jobs and the signer. There is no new round here, so no second try: unless a machine had passed on these
  inputs before, one failure of a job that isn't deterministic is enough. Auto-merge can land a change in the time the check takes. A merge
  queue can't: its group never takes a local answer.
- **A deploy** in the middle resumes the check, as it has a run of its own (`NewRun::checking`; `/runs/` and the app say "check of
  local answers"). One in the moment between taking the answer back and the new round leaves the old check until the pull
  request's next event, and so does a GitHub that fails just then.
- **A pull request closed during the new round** can keep "Running again": nothing looks at it after that.

### Which lines an agent wrote

A proposal ([#71](https://github.com/tinkworks/mek/issues/71)). mek can't see what ran on a laptop, so it
doesn't take a hook's word for who wrote a line. It checks a chain instead, and a line counts as an agent's
only when every link holds:

1. **Signed.** After each edit, the agent's hook signs `{repository, base commit, path, the file's hash
   before and after, the tool call}` with the user's private key. mek checks it with the public key.
2. **Sent at the time.** The hook sends the signed record at once, on the daemon's intake (hashes, never
   the file, as `crates/mek-server/src/unpushed.rs` does now). mek stamps the time it arrived, signs a
   receipt and appends it to a log it can't rewrite, so nobody can build a history later to fit a
   different push.
3. **Proven.** The record carries reseetz's proof that the tool call came from the model's response. Without
   it, a modified hook could sign edits a person typed as the agent's: the chain would agree and be false.
4. **Matched.** At the push, mek replays the proven edits on the base commit. Lines they produce are the
   agent's. Every other line is **unaccounted**, never "human": a shell command, a formatter, a person, or a
   hook that didn't run.

A push that differs from the last state the hooks sent is shown with the files that differ. None of this
changes a verdict on its own; a repository's settings may ask for provenance on what it merges.

## What Fly bills

From its [price list](https://fly.io/pricing.md) and, for the server, its
[documentation](https://docs.fly.io/about/pricing), 2026-12-13, `iad`, for 30 days:

| What | Price |
| --- | --- |
| mek's server, `shared-cpu-1x` with 1 GB | $6.70 |
| `performance-2x`, 2 CPUs and 4 GB | $66.00, or 9 cents an hour |
| `performance-8x`, 8 CPUs and 16 GB | $264.01, or 37 cents an hour |
| A stopped machine's disk | $0.15 per GB, not booked |
| A volume, a warm slot's or a box's | $0.15 per GB of its size, booked |
| Traffic out, North America and Europe | $0.02 per GB, once |

A volume costs its provisioned size every day it exists, its machine running or not, and Fly can't shrink one. So
each tenant's month books its warm slots' volumes, read from Fly when mek starts, after the reconcile
at start: each planned slot at the plan's size or its `size_gb` on Fly, the larger (a slot the reconcile emptied gets
its plan's volume again at its next job), and its volumes past the count as Fly has them; never less than the plan's
`count × gb` (#541; [machines.md](machines.md#warm-slots)).
`MEK_MACHINE_VOLUME_GB_MAX` caps how many GB they come to. Not booked: the root disks of stopped machines, the slots'
and the spares', because Fly's Machines API doesn't say how large one is; with traffic out, they can take a month past
its limit.

## A new Rust version

Dependabot, or anyone, changes `rust-toolchain.toml` in a pull request. mek needs no release for it:

- **Reused results:** none for the jobs that use Rust, because the version is one of their inputs.
  `lockRules`, `textLint` and the others without Rust keep theirs.
- **Cache:** what was compiled belongs to one Rust version, so the first run compiles everything, and
  its entry is for the new version, in that pull request's level. Main's stays, and the others use it. The
  downloaded crates are the same for every version.
- **Machine image:** unchanged. It has mek's tools and no Rust. A version that a machine meets for
  the first time is downloaded from static.rust-lang.org (134 MB for x86_64 Linux: 1.99.1 with the
  standard library, clippy and rustfmt, 2026-12-13), checked against its SHA-256 and cached under
  that version, in the level of the run that met it.

The version must be exact, as `1.99.1` or `nightly-2026-12-01`: `stable` changes without a commit, so
mek refuses it. And one of mek's tools can be too old for a new Rust: cargo-semver-checks reads a
format of rustdoc's that changes between versions. Then `publicApi` is red, says so, and needs a
release of mek after all.

Prepared machines change the last point: their image has main's Rust, and only another version is
downloaded.

## Limits

| Limit | Value |
| --- | --- |
| Source | 64 KiB |
| Steps | 1,000,000, the same on any machine |
| Computing between two waits | 1 s |
| Memory | 16 MiB |
| Log | 64 KiB |
| Whole run, with its waits | 1 hour |
| Jobs | 40, counted by mek |
| Files in the merge | 100,000, or 12 MiB of their names: a function that needs the list fails and says so |

A test runs the example under these. One gap: psychoscript can't interrupt a regular expression that
backtracks, so each program gets a thread of its own.

## What each tool must offer

lock-rules 0.4 has all of this, and mek links it. The other four released ones are programs without a
library target, and ci-setup is not released. Each needs a `[lib]`, with the command line (and clap) as
a thin user of it, and public functions that return their answer instead of printing it or exiting. The
logic of the first four is already separate and pure. Read at each `main` on 2026-12-13.

| Tool | Function and input | Answer | What is missing |
| --- | --- | --- | --- |
| ci-verdict | `Config::plan(&self, changed: &[String])` | `Plan`: for each check, `run` and `why` | `Config` from data, not only from TOML text |
| | `judge(&Plan, &BTreeMap<String, Job>)` | `(bool, String)`: green, and the summary | making a `Job` from code |
| lock-rules | `compare(old: &Lock, new: &Lock, allow_duplicate: &[String], warn: &[Kind])` | `Report`: `changes`, `warnings`, `problems` | |
| | `stale(lock: &Lock, with: &Lock, with_name: &str)` | crates compared, and the problems | |
| repo-rules | `Rules::parse(&str)`, `Rules::check(&self, only, paths, tree, read, base)`; `tree` is what git lists, `read` gives a file's text | `Checked`: `problems`, `notes` | reading a `Problem`'s place, rule and message |
| release-plan | `decide(&Version, &Event, Option<&Changelog>)`, `manifest::version(&str)` | `Decision`: `mode`, `why`, `version` | reading a `Decision`'s fields |
| one-unit | `test(dir, &Unit, name, extra)`, `affected(dir, base, options)`, `walk(dir, &Unit, name, &Range)` | `Verdict`, and the output | a directory as input (it uses the current one), and output that is returned |
| ci-setup | `ready(&Code, &[Want], &dyn Cache)` | for each part `hit`, `partial`, `miss` or a `Failure` | a cache that isn't GitHub's, which only Actions can reach, and no GitHub outputs |

## What psychoscript costs

mek uses version 0.10.3 without its locale tables. It brings 43 crates, 15 of them its JavaScript
parser. Today it is only a test's dependency, so the server doesn't carry it yet.

| In the server | Without | With |
| --- | --- | --- |
| Binary | 10.5 MB | 18.7 MB |
| Release build from nothing | 157 CPU seconds | 300 |
| `cargo check` from nothing | 46 CPU seconds | 66 |

Medians of 3 runs with version 0.9.0 on an Apple M3 Max, busy with other builds, 2026-12-13, in a copy of mek whose
`main` runs a program: `cargo build --release -p mek --features postgres`, `cargo check` likewise.

Against this repository's rules:

- Licenses and advisories pass, and nothing pulls in aws-lc.
- "One version of every crate" fails once it leaves the tests: its parser uses `phf` 0.14 and
  tokio-postgres 0.13. `deny.toml` then needs an exception for `phf` and `phf_shared`.
- It needs Rust 1.99.1. That is our toolchain, but `rust-version` says 1.99, so that has to rise.

## What Rune costs

- Its smallest web example is 7.9 MB of WebAssembly, 2.1 MB as Brotli, and took 216 CPU seconds and
  1.2 GB of disk to build (one run on an Apple M3 Max, 2026-12-13: `scripts/web-build.sh web-hello`
  at commit `7a70745`, the one rust-build pins). That day's newest commit, `1830f3f`, didn't compile
  for the web.
- It is not on crates.io. It is pinned to a commit, with patches that its users must repeat, so
  `app/` is a workspace of its own, as `desktop/` is in rust-build, and only its own CI step builds it.
- The browser build needs the `wasm32-unknown-unknown` target, Python and the exact `wasm-bindgen`
  version Rune names. mek then serves static files and allows WebAssembly on that one page.
- Rune calls its web target experimental. It draws on a canvas with WebGPU, and without it needs a
  second build or a slower fallback.
