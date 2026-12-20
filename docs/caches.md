# Caches and tool binaries

Decided by the owner on 2026-12-20, with the answers of the same day to the questions that followed, in the review of [#517](https://github.com/tinkworks/mek/pull/517) (it
replaces the question #506 raised). **Not built.** What is built today is in
[machines.md](machines.md#the-fetch-phase) and [design.md](design.md#who-may-write-the-cache). Anything marked
*Proposal* is not the owner's; *Open* is not decided yet, and nothing here may depend on it.

In the owner's words: "Mek should support caching fast path for mek most often used binaries across all orgs and
repositories. Also individual orgs can have cache groups for their repositories and set size and retention limits."

There are two stores in R2 with two rules, because what goes in them differs: files mek can check against their
upstream, and files a repository's own jobs wrote.

## 1. Mek's tool binaries

One versioned store for every org and repository, so the most used tools are on the fast path.

**Decided**

- **The fast path is by approval.** Usage only nominates a verified tool; nothing enters the store's fast path
  (across all orgs and repositories) without mek's operator approving it in mek's admin tools. A fast-path tool stays
  in the store while it is on the approved list.
- **Hash always, signature if any.** A tool is in the store only with a published upstream hash, which mek pins in its
  code (as it pins Bazel and the Android SDK packages today, `crates/mek-machines/src/fetch.rs`). When upstream signs
  its releases, the signature must check too. mek downloads from upstream, checks, and stores that version.
- **A tool that can't be verified** is not allowed ("known public source binaries should be hashable ... Mek tools that
  aren't known verifiable binaries that can be checked with their upstream sources should be banned"). A job that
  needs one fails and says why, naming the tool and the missing published hash.
- **Retention:** a version is kept 30 days after its last use. A fast-path tool stays while it is on the approved list.
- **cargo-xwin's Windows SDK and CRT are allowed, by Microsoft's hashes:** mek checks the files against Microsoft's
  manifest and keeps them in the store. This replaces the `~/.cache/cargo-xwin` cache of #483 and the `shared` level.
- **Only mek's server writes the store.** A job gets short-lived read-only signed URLs for the exact versions it needs,
  which expire when the job ends. A job can't write, list or read another version.

**Proposal**

- The object name has the tool, the version and the SHA-256, so a pin that changes is a new object, never an overwrite.
- The job is given the hash with the URL and checks it after the download, as `fetching::download` does for a pin
  today. The store's own check is the second one, so a bad object in the store fails a job, never runs.
- The manifest check for the SDK is a step of mek's server (it needs Microsoft's manifest, which changes), and the
  verified file list is stored beside the files. A job that gets the SDK reads only that list's files.

## 2. A repository's caches

For the files a job writes: crates, build output, anything a repository chooses. The repository picks, for each job,
whether it uses a cache and who may write it.

**Decided**

- **Per job.** Any repository can choose, for any job, whether it uses the cache, and whether the default branch, any
  other branch or pull requests may read it, write it, or both.
- **Default, for a repository that says nothing:** the default branch reads and writes; other branches and pull
  requests only read.
- **Forks:** a fork's pull request neither reads nor writes any cache.
- **Retention:** 7 days unused, and 10 GB for a repository. Past the size, the least recently used goes first. Both are
  settable.
- **Cost:** storage and operations count toward the tenant's monthly limit.
- **Cache groups:** each repository starts in a group of its own (7 days unused, 10 GB). An org can make groups, set
  their size and retention, and move repositories in. A group belongs to one org only; only the tool fast path
  crosses orgs.
- **Who sets them:** the org's owner and maintainers set groups, limits and each job's read and write rules, in mek's
  settings, and every change is logged (docs/settings.md, the audit log). The pipeline file may narrow a job's
  rights, never widen them.
- **A full group** drops the least recently used first, and writes keep working.
- **The old `shared/` objects are kept.** They are not read and not deleted.

**Proposal**

- Settings: the pipeline is the base branch's, so a pull request can't change it; the repository's code does run on
  the machine, so a value that lets a pull request write what the default branch reads is the one to log and show in
  the app.
- The policy is in the object name's key (`fetch/<repository>/<group>/<policy>/<key>`), so a changed policy never reads
  what another wrote.
- The level names stay `main` and `pr-<n>` for the default branch's and a pull request's; another branch gets
  `branch-<hash of its name>`.
- The cost is metered by the sum of the objects' sizes at each save and by the operations mek signs, not by listing the
  bucket.
- Expiry by a lifecycle rule on the bucket (as machines.md proposes for `pr-*`), and the size limit by mek's server
  at each save, as the bucket can't count a repository's bytes.

## 3. Cached signature and hash checks

For the lookups a verified tool or a package needs (GitHub releases, Maven, npm, crates.io and the like), mek caches the
answer of a check, so the caches stay fast and the lookups at the sources cost little.

**Decided**

- **A cached check has a TTL:** configurable, 24 hours by default.
- **Refresh in the background,** automatically and staggered, 10 to 5 minutes before an entry expires, in a job queue.
- **Yank or revocation before the TTL ends:** where a source has a feed for it, mek follows the feed and drops the
  cached check at once; where it has none, the TTL applies.

**The conflict with "nothing asks the database on a timer while mek is idle"** (AGENTS.md; it keeps Neon asleep,
docs/hosting.md, which says a poll every 15 minutes keeps it awake about 40% of the time). *Proposal:* the schedule
never asks Postgres on a timer, in three parts:

- **Only an entry used since its last check is refreshed.** An entry is a row with its source, its expiry and the time
  of its last use. A use (a job's signed URL, which already asks the database) sets the last use, and puts the entry in the
  refresh schedule *in memory* for the minutes before its expiry. When a mek that wasn't used has nothing used since the
  last check, it schedules nothing: an idle mek asks nothing, and its entries expire and are checked again when next
  used, which costs that use one lookup.
- **The schedule is in the process,** a timer in memory per entry, not a table read on an interval. A restart loses it;
  the entries it loses are refreshed at their next use. One start reads the table once (as the run recovery does at
  start), and arms only entries used within their last TTL.
- **The feeds** of yanks and revocations are the sources' own; mek reads them only while something was used since the
  last read, on the same rule, and a webhook that a source sends (GitHub's) needs no timer at all.

The cost of the rule is that a check that expired while mek was idle is made again by the first job that needs it,
instead of being fresh already. For a daily TTL that is one lookup per entry per idle day, and no database traffic.

**Open (for the owner).**

- Whether that cost is acceptable, or whether the refresh should keep entries fresh through idle periods and so keep
  Neon awake, which the rule forbids today.
- Which sources have yank or revocation feeds, and for the ones without, whether 24 hours is short enough for them
  (crates.io yanks and npm deprecations are not revocations of the hash, so a cached check can stay true for a yanked
  version; whether a job should still run it is for the owner).
- Whether the TTL is set per source, per tool or per org, and by whom (*Proposal:* the same layers and people as the
  cache settings).

## What replaces what

| Today (docs/design.md, "Who may write the cache") | Then |
| --- | --- |
| `shared`, written by every run, for mek's own tools' downloads (#483) | gone: those files are in the tool store, verified, and written by mek's server only. |
| `main-read`, the rule of #517: a pull request reads its own level and then main's and writes its own; main's clean job writes main's | the default of section 2 for a repository that says nothing, except that other branches and pull requests then only read, and a pull request's own level goes away unless the repository lets it write. |
| `own`: only the run's own level | a job that lets only pull requests read and write their own. |
| A `clean` job (`Cache::clean`) for what writes main's level | stays for any job a repository lets the default branch write: nothing a pull request could have left may reach what every run reads. |

The tool store makes the clean job unnecessary for mek's tools, as their files never come from the slot. It stays
for a repository's own cache.

## Still open

Asked of the owner, and nothing may be built on them:

- The admin tools' review of a nominated tool: what the operator sees (the tool, its pinned hash and signature, how many
  jobs and orgs nominated it), and whether a tool can be withdrawn from the fast path (and what a repository's job then
  does).
- What "used" means for the 30 days: a job's signed URL, or the job's end.
- Whether a repository that is moved to another group takes its cache objects along, or starts empty (*Proposal:* starts
  empty; the key names the group, so it can't read the old group's objects).
- How a tenant's monthly limit (cost) is shared among an org's groups, and what happens at the limit: reads still work
  and writes stop, or the job goes to GitHub's runners (design.md has the rule for machines).
- A fork's pull request in the tool store: it gets no repository cache; whether it may read the tool fast path
  (*Proposal:* yes, as tools are public and verified, and the job runs nothing mek didn't pin).

Not decided here: the setting's name and where it is stored (docs/settings.md has the layers), the app's
view of a cache, and `mek` commands for it (the app and CLI match one to one, AGENTS.md).
