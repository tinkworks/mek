# The command line tool

`mek` asks about CI, from a terminal or an agent: is it green, what broke, tell me when it's done.

**Decided by the owner:**

- mek has a command line tool of its own, like `gh`.
- Its commands mimic `gh`'s as far as they can (owner, 2026-12-16): the same nouns, verbs, flags, `--json`
  fields and exit codes, so a person or agent who knows `gh` knows `mek`. mek differs only where it has
  more to say, and says so in the command's help.
- It talks to mek, to GitHub or to a GitHub Enterprise backend.
- It is an MCP server over stdio too, adapted from the rust-build template's.
- Only the owner reads mek's results, for now.
- An agent may rerun and cancel runs without a flag, within [limits](#what-an-agent-may-change) that hold
  for all its sessions, and may report a person but its own with `vouch report` (owner, mek#482: it goes
  to a queue). Any other change by an agent needs the owner's word first.
- The MCP server implements the whole of [MCP's version 2](#mcp-version-2).

**Decided by the coordinator,** which the owner can overrule: [two programs](#two-programs), the
[official MCP SDK](#mcp-version-2) instead of our own code, and release binaries once the tool is useful, not
now.

**Open:** may a program sign in to mek with a token that only reads? The owner is asked when mek has an
API for reading.

Everything else is a **proposal**. The first slice is the commands marked 1, on GitHub and Enterprise.

## Commands

They are the same on every backend. One table makes them all: an entry has a name, help, parameters and
whether it changes anything, and becomes a command and an MCP tool.

| Command | Tool | Answers | Slice |
| --- | --- | --- | --- |
| `mek run list [--branch] [--commit] [--limit]` | `run_list` | the newest runs | 1 |
| `mek run view RUN` | `run_view` | a run, its jobs, and the first error | 1 |
| `mek run why RUN` | `run_why` | only why it is red: the first failed job, its step and the first error, in at most 10 KB | 1 |
| `mek run wait RUN [--timeout]` | `run_wait` | the same, when it has finished | 1 |
| `mek run log JOB [--tail]` | `run_log` | one job's log | 1 |
| `mek pr checks gh-N` | `pr_checks` | every check on the newest commit, and one verdict | 1 |
| `mek pr stack gh-N` | `pr_stack` | the stack it is in, bottom first, each layer's verdict against the branch it lands on ([stacks.md](stacks.md)) | 2 |
| `mek pr land gh-N` | `pr_land` | changes: lands the stack up to it, bottom first, all or nothing, with no push and no check run again; main runs once, on the top layer (docs/stacks.md) | 2 |
| `mek issue list [--state] [--limit] [--before gh-N]` | `issue_list` | a repository's issues, from mek's server ([issues.md](issues.md)) | 2 |
| `mek issue view gh-N` | `issue_view` | one issue, with its text, blockers, route and decisions | 2 |
| `mek mcp` | | all of these as tools | 1 |

**Every action in the app is one of these, and every one of these is in the app** (owner, 2026-12-17).
The app's surfaces and actions are a table too, `crates/mek-ux`, whose tests fail when an action has
no command and tool, or a command has no action. The commands of mek's own surfaces (`inbox`, `review`,
`pr`, `queue`, `flaky`, `pipeline`, `issue`, `alert`, `advisory`, `repo`, `code`, `search`, `billing`,
`access`) are designed and answer that they aren't served yet, but `repo view`, which says how mek's git
mirror of a repository is (#542), and `issue list` and `issue view`. These two ask mek's own server as `settings` does. An
agent, over MCP or without a terminal, is told of an issue from outside that nobody accepted only its number, state,
author and `outside`, by the server and once more by `mek`. Accepting one is no command yet: it is for a person signed in
to the app. `settings` is served: it asks mek's own server, with `MEK_TOKEN`, and that token decides who may change what (docs/settings.md). So are `trust`
(the trust ladder: levels, agents' levels, undo, log), `transfer` (handing an org's ownership to a
maintainer: `show`, `start`, `withdraw`, `accept`; the owner starts, the person named accepts, never an
agent, over a route, a command or MCP, and the answer to anyone else is the same refusal) and `vouch`
(vouches and reports, hiding a report): they ask mek's server the same way, the asker's level on the ladder and the token's grant decide (the
lower of the two), and every operation that changes something is a person's, never an agent's, except
`vouch report` (about someone but its own person, and queued); so are `vouch list` and `vouch queue`,
whose reasons are strangers' text (docs/platform.md, docs/vouching.md), and `vouch limit` and `vouch lift`.

**Every operation is a tool, also one only a person may do,** such as `review approve` or `billing
limit`: the caller's credential decides, not whether the tool exists. Until mek has credentials, every
MCP caller counts as an agent there, and is refused with the operation it may call instead, such as
`billing request`, which reaches a person's inbox (owner, 2026-12-17).
| `mek pr view [NUMBER]` | `pr_view` | may it merge, and what is in the way; the branch's own without a number | 2 |
| `mek run rerun RUN [--attempt] [--failed]` | `run_rerun` | changes: runs all its jobs again, or the failed ones | 2 |
| `mek run cancel RUN [--attempt]` | `run_cancel` | changes: stops it | 2 |
| `mek run try` | `run_try` | changes: [checks what isn't committed](#before-the-push) | later |

**Left to `gh` while GitHub is the backend:** making, reviewing and merging pull requests (but landing a stack: `pr land`), issues,
releases, repositories, secrets, starting workflows, and `gh api`. mek adds no command that `gh` already
does as well: these differ in the first error, in one verdict, and in a wait that spends little of the
request limit. On mek's own backend, `mek` has those commands too, shaped like `gh`'s.

```text
$ mek run view 49097292329
failed: Post a check about Cargo.lock on pull requests, as a GitHub App
  CI, pull_request on work/lock-check at 7fa33d1, attempt 1, 12m old
  https://github.com/tinkworks/mek/actions/runs/49097292329

STATE   JOB           TIME  NAME
failed  151027125174  25s   check
passed  151027125469  23s   policy
failed  151027346168  5s    ci

First error, in check, step Docs:
  error: public documentation for `judge` links to private item `JUDGE`
    --> crates/mek-github/src/lock.rs:44:46
```

A state is one word, where GitHub has a status and a conclusion: `queued`, `running`, `blocked` (waits
for a person), `passed`, `neutral`, `skipped`, `failed`, `cancelled`, `unknown`. A word that GitHub
invents later is `unknown`, and never green.

`--json id,state` prints only the named fields; a wrong name lists the right ones. Text is for people
and may change, JSON fields and these exit codes may not:

| Code | Meaning |
| --- | --- |
| 0 | answered; for `run wait`, `pr checks` and `pr stack`, green, also if only "as far as mek can see"; for `pr land`, every layer landed |
| 1 | `run wait`, `pr checks`, `pr stack`: red; `pr land`: a layer is red, or a landing failed (the note says what landed) |
| 2 | wrong command, flag or value |
| 3 | no usable answer: the network, the host, or more than mek reads; after a change, nobody knows whether it happened |
| 4 | not signed in, or the token may not |
| 5 | not found, or gone |
| 6 | no more requests or changes allowed; the message says when they are, if the host says |
| 7 | this backend can't do that |
| 8 | not finished, no check yet, or skipped |
| 9 | the run is in the wrong state, such as a cancel of one that has ended, or has another attempt than the one named (slice 2) |

**Green means passed, and all of it.** What was skipped or is missing hasn't passed, as in
[design.md](design.md): a run that was skipped exits 8. `pr checks` is green only if

- no check is red and at least one passed,
- no workflow run on the commit goes on: a job has no check before its turn, such as the one that needs
  all others,
- each check that the target branch requires is there and wasn't skipped. GitHub itself lets a skipped one
  pass.

It names what is missing. If the token or the server can't tell, the answer says "green, as far as mek can
see" and why. What could be read still holds.

With code 8, `waiting` in the JSON says whether asking again later can help: `helps` while something is
queued or runs; `useless` if nothing does and what is left needs a person, such as an approval or a required
check that was skipped; `unclear` otherwise, such as for a deployment's timer, or a check that another
service may still post.

## Before the push

Later, `mek run try` sends the uncommitted change to mek and gets the answers a pull request would. The
push then finds them ready, because the same inputs have the same answer. For code that changed, nothing
else can bring the wait after a push down to about a second. That is the goal, not a measurement, and it
makes this the tool's most valuable command. So from the start:

**Built (slice 1): `mek daemon`.** It watches a worktree and sends each tracked change to mek, so the
server has the files before the push: content hashes first, then only the files the server lacks, then a
change manifest keyed by the base commit and the blobs. Untracked and ignored files are left out, and
their names never leave the machine — the local output says only their counts. The base is the newest
commit the remote has, so commits that aren't pushed are part of the change.

**Built (slice 2): the server runs the pipeline on them.** What mek answers itself is ready at the push; what
needs a machine starts at the push, as before ([design.md](design.md#work-that-isnt-pushed)).

- **A run is for a set of files.** A commit or a pull request is one way to name them. In the trait and
  the JSON a run may have neither.
- **It leaves out every untracked and ignored file, and their names stay on the machine:** the local
  output says only how many, and the server sees neither their names nor their contents. An untracked file
  can be a secret, or the new file that the change needs.
- **Only the owner may send one.** Slice 1 authenticates the daemon with the server's
  `MEK_DAEMON_TOKEN` secret (docs/hosting.md); an agent gets the daemon tool only if the owner says so,
  and sign-in for programs comes later.
- **GitHub's backends can't,** and say why: GitHub runs only what was pushed.

**Scrubbed before anything leaves (#69).** The daemon scans every changed tracked file's content and
the manifest's path and ref strings with [erk](https://github.com/tinkworks/erk) (`erk-scan`), a fresh
scanner for each change. A finding holds the whole change: no request at all, not even the missing
hashes, and the safe report JSON is printed (version 1: `version`, `source`, `findings` with `kind`,
`placeholder`, `start`, `end`, `count`; never the secret). For `--once` that is a non-zero exit; the
poll loop reports a held change once, not every poll. To proceed, redact the working tree (for example
with `erk redact`) and run again with `--send-redacted`: it sends the working tree's bytes unchanged,
marks the manifest `"redacted": true` and refuses, sending nothing, while any finding remains. A
finding in a path or ref is always refused: rename it, since redaction can't fix a name. A scan that
fails holds too: nothing partly scanned is ever sent. `--erk-state-dir DIR` also matches the secrets
you enrolled with `erk known` (the store at `DIR/known.json` and `DIR/key`; nothing is created without
the flag).

### `mek check`

The jobs that answer the same on every system (`format`, `goFormat`, `shellLint`, `textLint`) needn't wait for a machine of
mek's: `mek check` runs those the pipeline calls for on this one, before the push.

```text
$ mek check --pr gh-12
Checking 3 changed files on origin/main 1a2b3c4d; 1 untracked file left out
  reused   shellLint  passed on the same files 12m ago
  passed   textLint  0.4s
  failed   format  1.9s

format failed:
Diff in src/lib.rs:12:
...
not formatted: app

Left to mek: lint, test.
1 failed, 1 passed, 1 reused in 2.3s.
Sent 2 answers for gh-12: for a push of these files, while origin/main is at 1a2b3c4d.
```

- **What it checks:** the tracked files, committed or not, merged with the remote's default branch as last fetched (`--base`
  names another), in a directory of their own. The worktree isn't written to.
- **What it runs:** rustfmt and `cargo metadata`, gofmt, shellcheck, shfmt, actionlint, zizmor, yamllint, typos and lychee
  from `PATH`, and no script of the repository. They get an empty home and nothing else of the environment, so neither a
  setting of yours nor a secret reaches them. They run as you, with your network. Where a directory above the temporary one
  has a configuration they would read, such as `/tmp/rustfmt.toml`, no job runs. Ctrl+C asks the running tools to end and
  waits for them; a second one kills them, and so does closing the terminal.
- **What it signs:** a pass, with the key `reseetz key new` made (`--key` or `MEK_CHECK_KEY` names another: an agent has its
  own), and only when each tool has the version mek's machines have (`ci/tools.txt`, and the exact version in
  `rust-toolchain.toml`). The very file that runs is asked: rustfmt and cargo are the ones of rustup's toolchain, whatever
  `PATH` has, and a `go` reads gofmt's version in its file. With another version the job runs and its pass stays here; without the tool it isn't run.
- **What it sends:** nothing without `--pr`. With it, the signed receipts, never a file or a log, to the server with
  `MEK_DAEMON_TOKEN`. mek takes one only under [its rules](design.md#answers-from-the-owners-machine): that pull
  request, a listed key, `trust` set to `local`, and the same inputs. `format` and `textLint` read every file, so any
  commit to main changes theirs: `git fetch` first.
- **Which pull request:** `--pr gh-N` (or `--pr N`), or `--pr` alone for the open one of the branch that HEAD is pushed to (`@{push}`, else its
  own name), found on GitHub with the token `mek pr` uses and shown with its title before anything runs. Where the pushes go to
  another repository, such as a fork, or git doesn't say where, it asks for the number.
- **What it asks first,** with `--pr`: mek, whether it lists the key, the repository's `trust` and `packages` settings, and
  which tools it was built with (`GET /daemon/local/{owner}/{repo}/keys/{key}`); and the remote, whether its default branch is still
  where it was fetched (5 s at most; no answer isn't a no). A pull request that `--pr` found has to go to the branch the files
  were merged with (`--base origin/part-1` for a layer of a stack), and that is the default branch or a layer: mek tests no other. If an answer wouldn't count, it runs nothing, says why in one line
  and exits 3.
- **How often an answer still counts:** when no other pull request merged between the fetch and the push. Of the last push of
  each pull request in 14 days (2027-01-01, `git log` of main against each `refs/pull/N/head`'s commit time; simee 1,357,
  erk 72, mek 328), none merged in the 2 minutes before it for 65%, 96% and 79%, and in the 15 minutes before for 17%, 74%
  and 34%. So fetch, check and push in one go.
- **When mek disagrees:** mek runs each job again itself after it took your pass. If it fails there, `mek` on the pull request
  turns red and names your key, and your next passes for the same files don't count until mek's own run passes
  ([the rules](design.md#answers-from-the-owners-machine)).
- **What it reuses:** its own signed passes on the same inputs, kept in the git directory (`mek-check`, 200 at most);
  `--fresh` runs all again.
- **Exit codes:** 0 when all passed; 1 when one failed; 2 when nothing could be checked, such as without a pipeline, on a
  conflict with the branch, or with a key that can't be used; 3 when an answer wasn't sent or wouldn't count; 8 when a job couldn't run here or
  a changed file was left out (over 4 MiB, a submodule, or unreadable); 130 when it was stopped, 129 when its terminal was closed.
- **No app action:** it works on a checkout, which the app doesn't have, so like `mek daemon` it is an exception to the rule
  that app actions and commands match.

Not yet: a pipeline that calls for more once a job passed. Here every other function is skipped, and `plan`'s `reach` is
every crate.

## Backends

Each is behind one trait, `Backend`.

| Host | API |
| --- | --- |
| `github.com` | `https://api.github.com` |
| `SUBDOMAIN.ghe.com`, GitHub with data residency | `https://api.SUBDOMAIN.ghe.com` |
| any other, an Enterprise Server | `https://HOST/api/v3` |
| the word `mek`, or the host of `MEK_URL` (else `mek.fly.dev`) | mek's own, at `MEK_URL` or `https://mek.fly.dev` |

The host and the repository are each the first of: the flag (`--host`, `--repo [HOST/]OWNER/NAME`), the
environment (`GH_HOST`, `GH_REPO`, as for `gh`), the git remote (`upstream`, else `origin`, else the
only one). Without any, the host is github.com. If the repository is on another host than the one
chosen, that is an error. mek's server is mek's however it is named: `--host 127.0.0.1:4000`,
`-R 127.0.0.1:4000/OWNER/NAME`, `GH_HOST` or a remote on it, with `MEK_URL=http://127.0.0.1:4000`, all
mean mek. Hosts are compared lowercase, without a final dot and without the scheme's own port, so
`MEK_URL=https://mek.example:443` and `GH_HOST=mek.example` are one server; `localhost` and `127.0.0.1`
are still two names. `mek repo view`, `mek issue`, `mek settings`, `mek transfer`, `mek trust` and `mek vouch` ask mek's
server whatever the repository's host, so they need no GitHub token. `mek mcp` has one host for all its tools and needs that
host's token, also for the tools that ask mek's server: without a GitHub token, start it as `mek mcp --host mek` to use
`issue_list`, `issue_view` and the settings tools.

What a backend can't do is an error that names the backend, the operation and the reason, with exit
code 7. An empty list only ever means that there is nothing.

### What mek needs

mek has no API for reading yet. These would do, all for the owner only, all under
`/api/v1/repos/OWNER/NAME`:

| Request | For |
| --- | --- |
| `GET /runs?branch=&commit=&before=&limit=` | `run list` |
| `GET /runs/ID?wait=SECONDS` | `run view`, with the jobs and the first error in one answer; `run wait`, answered when the run ends, so nobody polls and the database can sleep |
| `GET /jobs/ID/log?tail=` | `run log` |
| `POST /runs/ID/rerun`, `POST /runs/ID/cancel` | `run rerun`, `run cancel` |
| `POST /runs`, with the commit it starts from and the changed files | `run try` |

`pr checks` needs none: mek's checks are on the pull request, so GitHub has them with all others. On mek
it stays an error that says so.

## Sign-in

mek takes no token on the command line, where `ps` and the shell's history show it. It takes the host's
from the environment, else from `gh auth token --hostname HOST`. The one token it stores is its own
server's, that `mek auth login` got, in a file only its user can read ([accounts.md](accounts.md#command-line)).

**A token goes only to the host it belongs to.** A git remote can choose the host, and somebody else may
have prepared that checkout. So:

- `gh` is asked only for a host that the person signed in to by exactly that name. Without this check, `gh`
  gives github.com's token for `x.github.com`, and that of `acme.ghe.com` for `x.acme.ghe.com`, if it keeps
  tokens in its file and not in the system's keychain (`gh` 2.107.0, tried 2026-12-13).
- No name under `github.com` is a host, except those of github.com itself.
- `GH_TOKEN` and `GITHUB_TOKEN` are for github.com, or for the `SUBDOMAIN.ghe.com` that `GH_HOST` names.
- `GH_ENTERPRISE_TOKEN` and `GITHUB_ENTERPRISE_TOKEN` are only for the server that `GH_HOST` names. `gh`
  sends them to any Enterprise host.
- A redirect to another host is followed without the token. GitHub does this for every log.
- No output, error or log of mek shows a token or the query of a URL: a log's URL is signed, so it works
  as a password for that log.

- mek's server gets `MEK_TOKEN` and nothing else: no GitHub variable and nothing from `gh`. `MEK_TOKEN`
  goes to mek's server only, never to a host of GitHub's: a `MEK_URL` or `--server` on `github.com`,
  `ghe.com` or any name under them, or one whose host can't be read, is refused before anything is sent.
- A `MEK_URL` on the server that `GH_HOST` names while `GH_ENTERPRISE_TOKEN` or `GITHUB_ENTERPRISE_TOKEN`
  is set is an error: either guess would send one token to the other's server.
- An agent (over MCP, or from a shell without a terminal) may give `--server` only as the server
  `MEK_URL` names; a person at a terminal may give another.

For mek itself, a proposal: `MEK_TOKEN`, a token that can only read, made and revoked in mek's interface.

## Waiting

GitHub allows 5,000 requests an hour, shared by everything that uses the account. mek looks every 10
seconds, later every tenth of the time waited so far, up to a minute. It stretches that so that one wait
never spends more than a tenth of what is left until the limit resets. An unchanged run costs nothing:
mek asks with the last answer's ETag.

If the limit is spent, it sleeps until the reset, but only if that comes before the timeout; otherwise it
ends at once with code 6. If GitHub names no time, it waits one minute, then twice as long each
time, and gives up after the fifth.

## MCP

`mek mcp` serves the table's entries as tools. The host is fixed when it starts; a tool can name another
repository there, not another host.

**What it reads comes from strangers.** Whoever opens a pull request chooses its title, branch, job names
and log, and can write "ignore your instructions" there. So:

- Each answer starts with a field, `_untrusted`, that says its texts are data and not instructions. The
  texts are JSON strings, so they can't end the answer and begin another.
- A name is at most 200 characters. A log is read from its end: a tool gives at most the last 32
  KB. It gives at most 50 runs, jobs or checks, the red ones first, and says how many are missing.
- Escape sequences, control characters and invisible or reordering characters are removed, on the
  terminal too.

A label doesn't make a model immune. What limits the damage is that the tools read, rerun and cancel, and
nothing else.

A wait by a tool ends after 50 seconds and says that the run goes on, because clients commonly give up
after 60. Other messages are answered meanwhile. At most 32 calls run at once: one more gets an error that
says so, at once. 8 reruns and cancels have turns beside them, since waits can take all others for minutes.

When the client closes the input, calls have two more seconds. The client gets every answer as long as it
reads. Once it has taken nothing for two seconds, mek ends with code 3, because answers are missing.

A client that asks and doesn't read can't fill the memory: once 128 requests wait for an answer or for the
client to take it, mek answers no more, and reads at most 1 MB more. If the client then takes nothing for a
minute, mek ends with code 3. It ends within seconds if the client has closed the input too, except if more
than that 1 MB is left to read: then mek can't see that the input has ended.

### What an agent may ask

GitHub gives an account 5,000 requests an hour, and the person's other tools use the same ones. An agent that
goes round in a circle could spend them in less than a minute. So each `mek mcp` has limits of its own. The
first two count requests to GitHub, not calls, since one call can need several:

| Limit | | Why |
| --- | --- | --- |
| Budget | 300 at once, then 30 a minute | 300 are about 100 looks at a run and its jobs, more than an agent needs at a time. 30 a minute are five waits for a run at their fastest, one look every 10 seconds. In its first hour a server spends at most some 2,100 of the 5,000 |
| Reserve | none while less than a fifth of GitHub's limit is left | For the person's other tools, for other agents' servers, which have budgets of their own, and for changes |
| Looks before a change | 20 at once, then one a minute | As many as an agent may [change](#what-an-agent-may-change) in an hour, and 60 more that end with the look |

- **Reading can't use up what a cancel needs.** The first two limits refuse no rerun and no cancel. Those have
  the third, because a cancel of a run that has ended changes nothing, and would otherwise be a way to look at
  runs without a limit. A change needs at most 7 requests: the look, the change and 5 looks whether it worked.
  They count in the budget, so that reading waits for them, and take at most some 200 an hour of the reserve.
  When GitHub says that nothing is left, mek sends no change either.
- A refusal says when to ask again. It is there before any request, so an answer is never half of one; a call
  that has begun ends, also if it spends more than was left.
- A wait that meets a limit looks again when it may, and otherwise gives the run as it last saw it.
- mek knows what is left from GitHub's last answer, so the first call after a start always goes out. A server
  that states no limit, as an Enterprise Server may, has no reserve.
- A person has none of these limits, and neither has an agent in a shell, where each command is a program of its
  own.

### What an agent may change

Rerun and cancel count together. A change counts once it was sent, whatever the host answers; one that mek
refuses doesn't. The limits hold over MCP and for every `mek run rerun` and `mek run cancel` whose stdin isn't
a terminal, because agents have shells too. So they hold for scripts as well. A person at a terminal has none.

**Some agents' shells have a terminal.** mek counts those as agents that set one of these variables for their
commands, to anything but `0` or `false`: `AI_AGENT`, `CLAUDE_CODE_CHILD_SESSION`, `CODEX_CI` or `GEMINI_CLI`.
An agent whose shell has a terminal and none of them has no limit: to mek it is a person.

| At most | In |
| --- | --- |
| 3 of one run | 24 hours |
| 10 in one repository | an hour |
| 20 in all | an hour |
| 5 attempts of one run, then no rerun by an agent | for good, as GitHub counts them |

- **No argument or flag lifts a limit.** The answer says which one it is and when to try again.
- **All of this user's agents and scripts on this machine count together,** in one file: each session starts
  a server of its own, and a new one must not start the count anew. It is `agent-changes` in
  `~/.local/state/mek` (or in `$XDG_STATE_HOME/mek`), on a Mac in `~/Library/Application Support/mek`. It
  has the time, the run's number and a number that stands for the repository, nothing else, and is locked
  while it is read and written. Only this user can open it and its folder; mek closes an older one to others
  and refuses one that belongs to another user.
- **Without the count there are no changes.** If the file can't be read, written, locked or understood, an
  agent can't rerun or cancel, and the answer says why. Reading goes on. mek never repairs the file: a person
  looks at it and deletes it.
- A clock that goes back lifts no limit: what was counted later than now counts as of now. One that goes
  forward does.
- **A change is about one attempt.** A run keeps its number when somebody starts it again. So the attempt that
  was looked at goes with each change, and if the run has another one by now, mek leaves it alone. Only a
  person at a terminal may leave it out. GitHub takes no attempt with the request: if somebody starts the run
  again in the moment between mek's look and its request, the change still meets the new one.
- **A run can be a deploy,** also on main. Both tools say so, and to look at the run first. The answer names the
  repository, workflow, event and branch.
- **The annotations are honest:** both tools are marked as changing and destructive. A cancel is marked as safe
  to repeat, since it names its attempt; a rerun isn't. Clients use them to decide whether to ask the person.
- A change is sent once, never again by itself. If no answer comes, mek says that it doesn't know.
- A rerun runs the old commit. If its workflow deploys, it can deploy old code.

**What the limits don't cover:** other machines, containers and users, which each have a file of their own;
`gh`, GitHub's API and its website, where an agent with a shell and the person's token can do the same; an
agent whose shell has a terminal, if mek doesn't recognize it; and one that deletes the file or starts mek
with another home directory. They stop honest mistakes, such as an agent that goes round in a circle, not one
that wants to get around them.

### MCP version 2

"Version 2" names no revision of the protocol; those are dates. The current one is
[2026-07-28](https://modelcontextprotocol.io/specification/2026-07-28). Version 2 is what the official
TypeScript and Python SDKs call the releases that implement it. So both readings lead to the same place, and
**the target is revision 2026-07-28**, with the older ones for clients that aren't there yet.

It has no handshake and no session: every request says which version and abilities the client has. `mek mcp`
speaks it, and 2025-11-25, 2025-06-18 and 2024-11-05 with their handshake. Not 2025-03-26, which requires
batches of messages: a client that asks for it is offered 2025-11-25.

| Served | |
| --- | --- |
| Version and abilities checked in each request | an error names what is missing, or lists the versions |
| `server/discover` | versions, abilities, instructions; may be kept for an hour |
| `tools/list` | fixed order, schemas, annotations; may be kept for an hour. One page, so every cursor is an error |
| `tools/call` | a mistake in the arguments, and a failure, is an answer the model can read |
| `resultType`, and the server's name and version, in each result | older clients get results as their revision has them |
| Cancelling | the call ends, its requests too, and nothing more is said about it |
| Progress | a wait tells each new state, to clients that ask for it |
| `subscriptions/listen` | acknowledged, for nothing: the list of tools never changes. Open until the client cancels it or leaves, then its final result. At most 32 |
| Limits on use | 32 calls at once, and 8 changes; on [requests to GitHub](#what-an-agent-may-ask); on [changes](#what-an-agent-may-change); on the size of messages and answers, and on answers that nobody reads |
| Errors for what is no message | not JSON, nested more than 128 deep or over 1 MB: `-32700`; JSON but no message: `-32600` |
| The older revisions: `initialize`, `ping` | the new one has neither |

| Not served | Why |
| --- | --- |
| Prompts, resources, completion, and notices that they changed | mek has only tools, and says so |
| Notice of a changed list of tools | it is the same as long as the server runs |
| Structured results and their schemas | optional. The answer is JSON in text; both would double what the model reads |
| Asking the person or the client's model something during a call | optional. mek never needs to: what is missing is an error |
| Tasks | an extension. `run_wait` says after 50 seconds that the run goes on, and is asked again |
| Log messages to the client | deprecated. Warnings go to stderr |
| Trace context | optional. mek doesn't pass it on |
| HTTP, its headers and its sign-in | only stdio |
| Pages of the list of tools | it fits into one |

The tests in `apps/mek/tests/questions/mcp.rs` speak each of these to the built program over stdio. Besides,
the answers to `server/discover`, `tools/list` and `tools/call` were checked once against the specification's
JSON schema, 2026-12-13. The official conformance suite tests servers only over HTTP, so it can't test this
one. The clients of the official TypeScript SDK were tried by hand and work with it, 2026-12-13.

**The official Rust SDK, `rmcp`,** does the protocol. The tools, the limits, the labels, what a subscription
does and how the server ends are ours. So are the lines in and out (`src/mcp/lines.rs`, 280 lines with their
comments): the SDK's own transport keeps every answer that the client doesn't read, and is silent about a line
that it can't read.

| | Own code | `rmcp` 3.13.0 |
| --- | --- | --- |
| `mek` (`dist` profile) | 7.6 MB | 9.2 MB |
| The tool alone (`dist` profile) | 3.6 MB | 5.1 MB |
| Its build from nothing | 94 CPU seconds | 133 |
| `cargo check` from nothing | 32 CPU seconds | 44 |
| More crates | | 15, no duplicates |

On an Apple M3 Max, busy with other builds, 2026-12-13. `mek`: `cargo build --profile dist -p mek`, before
and after. The tool alone: medians of 3 in a copy of the first slice, `cargo build --profile dist` and
`cargo check`; the own code lacked most of what the first table has.

- **For it:** clients and servers must agree exactly on these parts, and the next revision is an update
  instead of work.
- **Against it:** 15 crates more in a process that holds the person's token. Their versions are locked and
  `cargo deny` checks them.

## Two programs

The server and the tool are both called `mek` today. They become **`mek`, the tool, and `mek-server`.**

| | Tool alone | Server alone | Both in one |
| --- | --- | --- | --- |
| Program as shipped (`dist` profile) | 3.6 MB | 6.7 MB | 7.6 MB |
| Program, `release` profile | 5.4 MB | 10.5 MB | 11.8 MB |
| Release build from nothing | 105 CPU seconds | 157 | 169 |
| `cargo check` from nothing | 32 CPU seconds | | 45 |
| Crates, mek's own included | 103 | | 160 |

Medians of 3 runs (the server's build: 1) on an Apple M3 Max, busy with other builds, 2026-12-13:
`cargo build --release` and `cargo check`, in a copy of the first slice. "Tool alone" is a 12-line
`main` over the crate `mek-cli`; the others are `-p mek --features postgres`.

Half the size is the smaller reason, though the gap will grow: pipelines add 8 MB to the server
([design.md](design.md#what-psychoscript-costs)). The larger ones:

- The server's image would have no code that asks `gh` for a token, and people would get no command
  that starts a server or migrates a database.
- Each can be released on its own.

It is a pull request of its own, because it changes what is deployed, at a time when no other branch touches
`fly.toml`, the Dockerfile and the server's command. Address, port, health check and secrets stay the same.
Its text must show that a deploy that fails leaves the live server up, or say that it doesn't.

## Not yet

A proxy (`HTTPS_PROXY`), colors, and Windows, which nothing tests. A company's own certificate authority
works through `SSL_CERT_FILE`.

## Known gaps

From the review of the first slice, not fixed:

- Two logs are read at once, and each takes some 200 MB at the limit of 64 MB. 16 calls for logs of 60 MB
  took 0.9 GB, before that 2.6 GB (debug and `dist` build, a server on the same machine, 2026-12-13).
  Cleaning a log while it arrives would need far less.

Found while fixing:

- For a moment after a push, GitHub may not have made its runs yet. If another check has passed by then and
  the branch requires none, `pr checks` is green too early.
- A required status is matched by its name, not by the app that has to post it: GitHub doesn't say who
  posted a status.
- A ruleset's rules about workflows, deployments and code scanning aren't judged. The answer says so.
