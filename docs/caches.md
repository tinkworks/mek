# Caches and tool binaries

Decided by the owner on 2026-12-20, in the review of [#517](https://github.com/tinkworks/mek/pull/517) (it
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

- **Hash always, signature if any.** A tool is in the store only with a published upstream hash, which mek pins in its
  code (as it pins Bazel and the Android SDK packages today, `crates/mek-machines/src/fetch.rs`). When upstream signs
  its releases, the signature must check too. mek downloads from upstream, checks, and stores that version.
- **A tool that can't be verified** is not allowed ("known public source binaries should be hashable ... Mek tools that
  aren't known verifiable binaries that can be checked with their upstream sources should be banned").
- **cargo-xwin's Windows SDK and CRT are allowed, by Microsoft's hashes:** mek checks the files against Microsoft's
  manifest and keeps them in the store. This replaces the `~/.cache/cargo-xwin` cache of #483 and the `shared` level.
- **Only mek's server writes the store.** A job gets short-lived read-only signed URLs for the exact versions it needs,
  which expire when the job ends. A job can't write, list or read another version.

**Open**

- What happens when a tool can't be verified at a version a repository asks for: the job fails, the tool is skipped, or
  the call goes to GitHub's runners.
- How long the store keeps a version no job has used.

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
- **Cache groups:** an org can make groups of its repositories and set the size and retention limits for a group.

**Open**

- Who may change a repository's cache settings, and so who may let a pull request write what the default branch reads.
- Whether the objects the `shared` level wrote (`fetch/<repository>/shared/`) are deleted. Until then nothing reads them
  and nothing deletes them.

**Proposal**

- Settings: a job's own option in `mek/pull-request.js` may only narrow what the repository's setting allows. The
  pipeline is the base branch's, so a pull request can't change it; the repository's code does run on the machine, so a
  value that lets a pull request write what the default branch reads is the one to guard.
- The policy is in the object name's key (`fetch/<repository>/<group>/<policy>/<key>`), so a changed policy never reads
  what another wrote.
- The level names stay `main` and `pr-<n>` for the default branch's and a pull request's; another branch gets
  `branch-<hash of its name>`.
- The cost is metered by the sum of the objects' sizes at each save and by the operations mek signs, not by listing the
  bucket.
- Expiry by a lifecycle rule on the bucket (as machines.md proposes for `pr-*`), and the size limit by mek's server
  at each save, as the bucket can't count a repository's bytes.

## What replaces what

| Today (docs/design.md, "Who may write the cache") | Then |
| --- | --- |
| `shared`, written by every run, for mek's own tools' downloads (#483) | gone: those files are in the tool store, verified, and written by mek's server only. |
| `main-read`, the rule of #517: a pull request reads its own level and then main's and writes its own; main's clean job writes main's | the default of section 2 for a repository that says nothing, except that other branches and pull requests then only read, and a pull request's own level goes away unless the repository lets it write. |
| `own`: only the run's own level | a job that lets only pull requests read and write their own. |
| A `clean` job (`Cache::clean`) for what writes main's level | stays for any job a repository lets the default branch write: nothing a pull request could have left may reach what every run reads. |

The tool store makes the clean job unnecessary for mek's tools, as their files never come from the slot. It stays
for a repository's own cache.

## Not decided here

Everything marked *Open*, and: the setting's name and where it is stored (docs/settings.md has the layers), the app's
view of a cache, and `mek` commands for it (the app and CLI match one to one, AGENTS.md).
