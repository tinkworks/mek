# mek

mek is a self-hosted CI service. GitHub keeps the code and the pull requests; mek is the backend of
a GitHub App that decides which checks a change needs and posts the results on the pull request. It
is early work: parts of it are built, and others are only planned.

**What it does.** A repository says what a pull request has to pass in `mek/pull-request.js`, a
small [psychoscript](https://github.com/anomalyco/psychoscript) program. GitHub tells mek about the
pull request. mek runs that program on the files as they would be after the merge. Each call to one
of mek's functions is a job, and one check, `mek`, lists the jobs; it passes only if every job that
counts passed. A repository without the file gets one check instead, `mek / Cargo.lock`, about its
root `Cargo.lock`.

The live service at <https://mek.fly.dev> does this for this repository's pull requests
([mek/pull-request.js](mek/pull-request.js)), next to its GitHub Actions CI.

**Built.**

- Functions that need no extra machine: `plan` (which checks the change needs), `lockRules`
  ([lock-rules](https://github.com/tinkworks/lock-rules)), `repoRules` and `nagz` (a Rust linter).
- Reusing a passed result when the inputs are the same, for `plan`, `lockRules`, `repoRules`,
  `nagz`, `actions`, `format`, `goFormat`, `shellLint` and `textLint`. mek doesn't yet name the inputs of
  compiling, Clippy or tests, so it doesn't reuse their results this way. On a machine, `clippy`
  skips a crate that passed before with the same key.

**Built, but needs setting up** ([docs/hosting.md](docs/hosting.md#how-it-starts)):

- Jobs on machines, such as `lint`, `test` and `format`. mek starts Fly Machines, behind an
  interface that another provider can implement. It needs a monthly spending limit for the
  repository's owner, kept in mek's database; without one no machine starts. At the limit no more start, unless the limit is
  set to only warn.
- `actions`, which starts one of the repository's GitHub Actions workflows. The GitHub App needs
  permission to do that.
- [Runners](docs/runners.md) on computers you keep yourself, such as a Mac, and
  [boxes](docs/boxes.md), machines to run your own commands on.
- `provenance`, which says what changed lines agents' signed edit records account for.
- [Accounts](docs/accounts.md), and receiving unpushed changes from `mek daemon`, whose
  jobs that need no machine are answered before the push.

**Planned, not built.** GitHub's runners taking over a fork's machine jobs, and those past the
limit, and running machine jobs on unpushed changes. A pull request from a fork never gets a
machine, so today a job in it that needs one usually has no answer. The [app](app/README.md) shows
runs, their logs and pull requests; its other screens show sample data.

How it will work, what a pipeline looks like, and what comes first: [docs/design.md](docs/design.md).
Settings (server, tenant, repository, CR trailers): [docs/settings.md](docs/settings.md).
Caches and tool binaries (decided 2026-12-20, not built): [docs/caches.md](docs/caches.md).
The platform mek is part of, and what its owner decided about it: [docs/platform.md](docs/platform.md).
How the tools mek links release, from the newest green `main`: [docs/releasing.md](docs/releasing.md).

How it is hosted, what a stranger can reach, and the one-time setup:
[docs/hosting.md](docs/hosting.md).

## A first pipeline

The repository needs a mek server ([one-time setup](docs/hosting.md#one-time-setup)). Its GitHub App has to be installed
on the repository, and `MEK_GITHUB_REPOSITORIES` has to name it: mek ignores any other
([switching it on](docs/hosting.md#switching-it-on)). Then add `mek/pull-request.js` on a branch and open a pull request. This
one is for a Rust project, and starts no machine:

```js
const { rust } = await plan({
  full: ["mek/**"], // a change here runs every check, and so does a file that nothing below covers
  nothing: ["*.md", "docs/**"],
  check: { rust: { paths: ["**/*.rs", "**/Cargo.toml", "Cargo.lock"] } },
});

await Promise.all([
  lockRules({ when: rust }), // what changed in Cargo.lock
  nagz({ when: rust }), // lints every Rust file without compiling; warnings fail
]);
```

A check named `mek` appears on the pull request, with a row for each job. From a branch in the repository the file
is used as the pull request leaves it, so you see what it does before you merge it. To compile and test, add
`lint({ when: rust })` and `test({ when: rust })`. They need [machines](docs/machines.md), which the server starts only
with their settings and a [monthly limit](docs/hosting.md#monthly-limits). Everything that a pipeline can call:
[docs/design.md](docs/design.md#what-a-pipeline-can-call).

## The command line

```bash
cargo install --locked --git https://github.com/tinkworks/mek mek
gh auth login      # mek asks GitHub with gh's token
mek run list       # in a checkout: its newest GitHub Actions runs; `mek run why <run>` says why one is red
```

It doesn't show the runs of pipelines yet: those are in the `mek` check and the app.

## Quick start

To run the server from this checkout:

```bash
cargo run -p mek -- serve                             # http://127.0.0.1:8080, no database
cargo run -p mek -- get http://127.0.0.1:8080/healthz # {"status":"ok"}
```

With Postgres, through Docker:

```bash
cargo run -p mek -- devup up postgres && eval "$(cargo run -q -p mek -- devup env)"
cargo run -p mek --features postgres -- serve --migrate
```

`DATABASE_URL` is the app's database. `DATABASE_URL_DIRECT` is the same database without a
connection pooler in between, for migrations and the job queue's `LISTEN`; leave it out when there
is no pooler. `sslmode` is `disable`, `prefer` (the default) or `require`.

### Commands

`mek --help` lists them; `mek <command> --help` gives the flags. The hosted service runs `serve`, and
the machines it starts run `job`. The first three ask about CI, on github.com or a GitHub Enterprise
Server, with the token `gh` has; only `rerun`, `cancel` and `pr land` change anything ([crates/mek-cli](crates/mek-cli/README.md)).

| Command | |
| --- | --- |
| `mek run list\|view\|why\|wait\|log\|rerun\|cancel` | runs on GitHub, one run, why it is red, waiting for it, a job's log; starting one again, stopping one |
| `mek pr checks` | a pull request's checks, and whether they are green (`mek pr checks gh-12`) |
| `mek pr stack\|land` | a stack of pull requests, each layer's verdict; landing all of it at once, with no push and no check run again ([docs/stacks.md](docs/stacks.md)) |
| `mek pr list\|view\|diff\|create\|merge\|close`, `mek review view\|approve\|comment\|claim\|handoff\|resolve` | changes and review on mek: designed, and not served yet |
| `mek inbox list\|done\|snooze\|delegate`, `mek queue list`, `mek flaky list`, `mek pipeline view` | what needs you, main and the queue, flaky tests, the pipeline: designed, not served yet |
| `mek issue list\|view` | a repository's issues from mek's copy, and one with its text and mek's own fields; asks mek with `MEK_TOKEN` or what `mek auth login` kept. An agent isn't told the title, text or labels of one from outside until a maintainer accepts it ([docs/issues.md](docs/issues.md#whose-words-an-agent-reads)) |
| `mek issue create\|claim\|close\|import`, `mek milestone list`, `mek alert list\|view\|delegate\|dismiss`, `mek advisory list\|view\|report\|publish` | issues, milestones, security alerts, private advisories: designed, not served yet |
| `mek repo view` | a repository mek serves: whether mek's git mirror of it is current, behind, missing or failing, its last push and last fetch; asks mek with `MEK_TOKEN`, a person's |
| `mek repo add\|archive\|restore\|export`, `mek code view\|refs`, `mek search code\|repos` | repositories and code: designed, not served yet |
| `mek billing view\|limit\|request`, `mek access list\|grant\|revoke` | money and who may do what: designed, not served yet. Each is an action in the app too ([crates/mek-ux](crates/mek-ux/README.md)) |
| `mek auth login\|status\|logout` | sign this command line in to your mek account by approving a code on the account pages, in a browser where you are signed in; the token is kept in a file only you can read (`~/.config/mek/hosts.toml`), and `MEK_TOKEN` wins when set; needs a server with `MEK_ACCOUNTS=open` ([docs/accounts.md](docs/accounts.md#command-line)) |
| `mek mcp` | the same as tools for an agent, over stdin and stdout |
| `mek serve` | the server (`--database-url`, `--migrate`, `--jobs`, `--internal-addr`, `--app-dir`) |
| `mek migrate status\|up\|up-one\|down\|force\|list` | schema migrations (`--fake` needs no database) |
| `mek trust-ids backfill` | for mek's operator, where the server runs: store GitHub's ids of the tenants and owners recorded before the trust ladder kept them, where GitHub confirms them, and list the levels left without one (`--dry-run` stores nothing; [docs/platform.md](docs/platform.md)) |
| `mek jobs ping\|counts\|work` | enqueue a ping on a `mek serve --jobs` through its internal address (`--server`, `MEK_INTERNAL_ADDR`); count and run background jobs |
| `mek get`, `mek loadgen` | HTTP/1.1 + HTTP/2 client, load generator |
| `mek cert` | self-signed certificates for development |
| `mek grotz login` | let this checkout's Bazel use its repository's grotz: writes the address and key that `grotz tenant show` gives on this computer to `user.bazelrc`, which git must ignore, and prints neither (`--tenant` for another, or for one that grotz's `tenant.sh` made, `--client laptop\|lane`, `--output FILE`; [docs/bazel.md](docs/bazel.md#using-grotz)) |
| `mek requests deleted` | for mek's operator, where the server runs: a repository's deleted requests, with their text; each look is logged ([docs/requests.md](docs/requests.md#meks-operator)) |
| `mek requests restore` | take back a deletion, by its entry in the action log |
| `mek requests remove` | ask to remove a request's text for good (`--why secret-purge\|legal-takedown`) |
| `mek requests confirm` | ask the second time: starts the wait |
| `mek requests override` | end a removal's wait |
| `mek requests cancel` | drop a removal |
| `mek requests complete` | remove the request, once confirmed and waited for or overridden |
| `mek grotz assign` | for mek's operator, where the server runs: make a grotz app a tenant's own and its `grotz` setting (`--tenant`, then `--app APP`, or `--shared` for the one `GROTZ_APP` names; it never prints the name; [docs/settings.md](docs/settings.md#whose-a-grotz-name-is)) |
| `mek hook keygen\|pre\|post` | the agent harness's hooks: sign a record of each edit and send it to mek's provenance log (`--key`, `--server`) |
| `mek settings list\|get\|set\|delete\|log` | the settings mek's server stores for a repository (`-R OWNER/NAME`) or a tenant (`--owner OWNER`), and who changed them; the token is `MEK_TOKEN` |
| `mek transfer show\|start\|withdraw\|accept` | hand an org's ownership to a maintainer (`--owner OWNER`, required to start and to accept, else the repository's): only the owner starts, with the login as the ladder keys it shown; it takes effect when that person accepts, and the old owner becomes a maintainer; a person's, never an agent's ([docs/platform.md](docs/platform.md)) |
| `mek trust list\|set\|agent\|undo\|log` | the trust ladder on mek's server for a tenant (`--owner OWNER`, else the repository's): who is at which level, change a person's level or an agent's, undo a change, who changed what; a person's, never an agent's; the token is `MEK_TOKEN` ([docs/platform.md](docs/platform.md)) |
| `mek vouch add\|report\|retract\|list\|queue\|hide\|unhide\|log\|limit\|lift` | vouches and reports about people in a repository (`-R OWNER/NAME`): vouch if vetted, report if you can sign in (a stranger's or an agent's goes to a queue; a report by someone vetted or above limits the reported person for 24 hours), retract your own, read what was said and the queue as a maintainer, hide a report and who did, read a limit (your own, or a maintainer's) and lift it as a maintainer; an agent only reports, never reads ([docs/vouching.md](docs/vouching.md)) |
| `mek session list\|view` | your app sessions on mek's server: where each window was, and the address that opens it, to pick up where you left off; the token is `MEK_TOKEN` |
| `mek check` | run the pipeline's checks that answer the same on every machine (`format`, `goFormat`, `shellLint`, `textLint`) on your tracked files before the push, with no script of the repository; `--pr gh-N` signs each pass with your reseetz key and sends it, so the push finds its answer (`--base`, `--fresh`, `--key`, `--server`, `--repo`; [docs/cli.md](docs/cli.md#mek-check)) |
| `mek daemon` | watch a worktree and send each tracked change to mek, before the push (`--once`, `--poll`, `--server`, `--repo`, `--send-redacted`, `--erk-state-dir`) |
| `mek job` | run the job a machine was started for (`MEK_JOB`, `MEK_JOB_TOKEN`): fetch its source, run its command with no shell and no network where the host allows, send the log and the report to mek (`--server`, `--dir`) |
| `mek tool shell-lint\|shell-test\|python-test\|go-format\|go-test\|python-lint\|clippy\|coverage\|features\|fmt\|keep-lock\|with-cfg\|locked\|once\|bridge\|release-check\|rustdoc` | on a machine: what a pipeline function runs when one command isn't enough, with only the tools mek's image pins (docs/design.md) |
| `mek box run\|login\|logout` | run a command on a box, a Fly machine of up to 16 CPUs kept for you with its cache: send the worktree's unpushed files, then follow the log (`--size`, `--limit`, `--base`, `--net`, `--trace`); sign in for boxes with your GitHub account ([docs/boxes.md](docs/boxes.md)) |
| `mek runner run\|token` | a machine you keep yourself, such as your Mac: ask mek for jobs over an outgoing connection and run each with `mek job`, as each slot's own user, only for the repositories named (`--name`, `--repo`, `--slots`, `--root`, `--user-prefix`, `--max-load`, and `--host-network`, without which a Mac takes no jobs; [docs/runners.md](docs/runners.md)); print a runner's token from `MEK_RUNNER_SECRET` |
| `mek devup up\|down\|ps\|logs\|restart\|env` | the local stack in [docker-compose.yml](docker-compose.yml) |
| `mek scaffold crate\|command <name>` | generate a new crate or subcommand (`--dry-run`; never overwrites) |
| `mek inspect --scenario steady\|bursty\|noisy` | the event bus under load, as a streaming report |

### API

The public listener (`--addr`) answers anyone. The internal one (`--internal-addr`, off by default)
must not be reachable from the internet. Unserved GitHub API paths (`/repos/…`, `/graphql`, `/user`,
`/rate_limit`) answer 501, not 404: [docs/github-api.md](docs/github-api.md). Any other path is a 404.

Under `/api/app/` and `/daemon/`, the `{number}` of a pull request, issue or milestone is GitHub's and is written
`gh-12` ([docs/issues.md](docs/issues.md#numbers)); the bare `12` of before means the same. The `/repos/…` routes are
GitHub's own shape, with its bare numbers.

| Route | Listener | |
| --- | --- | --- |
| `GET /` | public | leads to the app at `/app/`; without `--app-dir`, a static page that says what this is; with Cloudflare Access configured, only for an admin signed in through it ([docs/access.md](docs/access.md)) |
| `GET /admin/` | public | which admin is signed in through Cloudflare Access; a 404 until `MEK_ACCESS_TEAM`, `MEK_ACCESS_AUD` and `MEK_ADMIN_EMAILS` are set |
| `GET /limits/` | public | every tenant's monthly spending limit and what of it is spent or booked, for an admin signed in through Cloudflare Access; a 404 without Access |
| `GET /runs/` | public | mek's newest runs (`?repo=owner/name` for one repository) with their jobs, verdicts and times, for an admin signed in through Cloudflare Access; a 404 without Access or without `DATABASE_URL` |
| `GET /api/app/repositories` | public | the app's JSON: every repository mek has a run of, with its newest run; only for an admin signed in through Cloudflare Access; a 404 without Access or without `DATABASE_URL`, as the three below |
| `GET /api/app/runs` | public | a page of runs, newest first (`?repo=owner/name`, `?before=ID`, `?limit=N` up to 50); as above |
| `GET /api/app/runs/{id}` | public | one run with its jobs; as above |
| `GET /api/app/runs/{id}/jobs/{job}/log` | public | a job's check summary with the end of its log, masked as on the check; as above |
| `GET /api/app/mirrors` | public | whether mek's git mirror of each repository of `MEK_GITHUB_REPOSITORIES` is there and current, its last push and fetch, its size, and the disk's; only for an admin signed in through Cloudflare Access; a 404 without Access or `MEK_GIT_DIR` |
| `GET /api/app/repositories/{owner}/{repo}/refs` | public | a repository's branches and tags from mek's git mirror (`?after=REF`, `?limit=N` up to 500); only for an admin signed in through Cloudflare Access, only for a repository of `MEK_GITHUB_REPOSITORIES`; a 404 without Access or `MEK_GIT_DIR`, a 503 `mirror_unready` until the mirror has a ref, as the three below |
| `GET /api/app/repositories/{owner}/{repo}/tree` | public | one directory at a ref (`?ref=`, `?path=`, `?after=NAME`, `?limit=N` up to 1000); as above |
| `GET /api/app/repositories/{owner}/{repo}/file` | public | a file's text at a ref (`?ref=`, `?path=`); a binary file, or one over 1 MiB, is named and not sent; as above |
| `GET /api/app/repositories/{owner}/{repo}/commits` | public | a ref's commits, newest first (`?ref=`, `?before=COMMIT`, `?limit=N` up to 100); as above |
| `GET /api/app/repositories/{owner}/{repo}/pulls` | public | a page of 20 pull requests from GitHub, newest first (`?state=open` or `closed`, `?after=NEXT`); only for an admin signed in through Cloudflare Access, only for a repository of `MEK_GITHUB_REPOSITORIES`; a 404 without Access or the GitHub App, a 503 `github_budget_low` while the installation's hourly budget is kept for runs, as the two below |
| `GET /api/app/repositories/{owner}/{repo}/pulls/{number}` | public | one pull request: title, description as text, author, branches, draft, mergeable, counts; as above |
| `GET /api/app/repositories/{owner}/{repo}/pulls/{number}/checks` | public | mek's runs of the pull request on its head, and GitHub's other check runs there; as above |
| `GET /api/app/repositories/{owner}/{repo}/pulls/{number}/conversation` | public | the comments, reviews and review threads (path and line) from GitHub, at most 200 of each; as above |
| `GET /api/app/repositories/{owner}/{repo}/pulls/{number}/files` | public | a page of 50 changed files with additions and deletions (`?after=NEXT`), from mek's git mirror where it has the commits, else from GitHub (a fork); as above |
| `GET /api/app/repositories/{owner}/{repo}/pulls/{number}/patch` | public | one changed file's hunks (`?path=`, `?page=` as the files page said); a binary file, or a patch over 512 KiB or 10,000 lines, is named and not sent; as above |
| `GET /api/app/repositories/{owner}/{repo}/pulls/{number}/stack` | public | the stack it is in, bottom first ([docs/stacks.md](docs/stacks.md)): each layer's head, verdict, what holds it and how many of its jobs were reused; as above |
| `GET /api/app/repositories/{owner}/{repo}/issues` | public | a page of 50 issues from mek's copy ([crates/mek-issues](crates/mek-issues/README.md)), highest number first (`?state=open`, `closed` or `all`, `?before=NEXT`), brought up to date with GitHub first, at most once a minute; `sync` says whether every issue is in and why not; `outside` marks the words of an outsider that no maintainer accepted, which an agent isn't told ([docs/issues.md](docs/issues.md#whose-words-an-agent-reads)); `?limit=` up to 100; only for an admin signed in through Cloudflare Access, only for a repository of `MEK_GITHUB_REPOSITORIES` |
| `GET /api/app/repositories/{owner}/{repo}/issues/{number}` | public | one issue: its text with the `digest` that accepts it, and mek's own blockers, route and decisions, or a 503 `not_copied` while mek's copy may lack it; as above |
| `GET /api/app/repositories/{owner}/{repo}/milestones` | public | a page of 50 milestones from GitHub, the least done first (`?state=open` or `closed`, `?after=NEXT`), not stored; for whom and when as the pull requests above, and a 503 `issues_refused` while the App may not read issues |
| `GET /api/app/repositories/{owner}/{repo}/milestones/{number}` | public | one milestone, and a page of its issues from GitHub without its pull requests (`?state=`, `?after=NEXT`), `outside` also where a maintainer accepted one; as above |
| `GET /auth/github/start` | public | sends an admin signed in through Cloudflare Access to GitHub to sign in, with `state` and PKCE ([docs/access.md](docs/access.md#acting-as-yourself-on-github)); a 404 without Access or `MEK_GITHUB_ACTIONS_CLIENT_ID` and `..._SECRET`, as the three below |
| `GET /auth/github/callback` | public | where GitHub sends them back: the sign-in is kept sealed in their browser's cookie and nowhere else, and they land on `/app/`; as above |
| `GET /api/app/github` | public | whether the admin is signed in to GitHub, and as whom; as above |
| `POST /api/app/github/signout` | public | ends that sign-in, at GitHub too; only mek's own pages may; as above |
| `POST /api/app/repositories/{owner}/{repo}/pulls/{number}/comments` | public | a comment on a pull request, as the admin signed in to GitHub, with their own token; only for a repository of `MEK_GITHUB_REPOSITORIES` and only from mek's own page ([docs/access.md](docs/access.md#what-they-may-do)); a 404 without both GitHub Apps and Access, as the six below |
| `POST /api/app/repositories/{owner}/{repo}/pulls/{number}/reviews` | public | a review (approve, request changes, comment) of the head they saw, refused if it moved; as above |
| `POST /api/app/repositories/{owner}/{repo}/pulls/{number}/threads/{comment}/replies` | public | a reply in a review thread; as above |
| `POST /api/app/repositories/{owner}/{repo}/pulls/{number}/line-comments` | public | a comment on a line of the diff at the head they saw; as above |
| `POST /api/app/repositories/{owner}/{repo}/pulls/{number}/merge` | public | merges the head they saw into the base they saw, squashed unless they ask otherwise, by a way the repository allows; as above |
| `POST /api/app/repositories/{owner}/{repo}/pulls/{number}/land` | public | lands the stack they saw, up to this pull request, bottom first, or nothing if a layer moved or is held; as above |
| `POST /api/app/repositories/{owner}/{repo}/pulls/{number}/state` | public | closes or reopens; as above |
| `POST /api/app/repositories/{owner}/{repo}/issues/{number}/own` | public | replaces mek's own blockers, route and decisions of an issue (`{"revision", "own"}`, the revision as the issue's `own_revision`), in mek's store and its action log, nothing on GitHub; for the same and from the same page as the writes above, and a 403 for an agent; refused (409) when someone wrote first, and (422) when the text holds what looks like a secret |
| `POST /api/app/repositories/{owner}/{repo}/issues/{number}/own/{entry}/undo` | public | puts back what that write replaced, while nothing wrote since (409), and logs it as its undo, which can be undone the same way; as above |
| `POST /api/app/repositories/{owner}/{repo}/issues/{number}/accept` | public | accepts the text of an issue from outside, so that agents may read it: `{"digest"}` as the issue was read with, refused (409) when the text is another by now and (400) when it was shown cut; in mek's store and its action log; for the same and from the same page as the writes above, and a 403 for an agent |
| `POST /api/app/repositories/{owner}/{repo}/issues/{number}/accept/{entry}/undo` | public | takes that back, while nothing changed it since (409), and logs it as its undo, which can be undone the same way; as above |
| `GET /healthz` | public | the process answers, 503 while a new machine warms up beside the old one; it never asks the database |
| `POST /github/webhook` | public | pull requests of the allowed repositories, signed by GitHub; a 404 until the GitHub App is set up |
| `POST /daemon/blobs/missing` | public | `{"hashes": ["<64hex>", ...]}`: which of the hashes aren't stored; a 404 until `MEK_DAEMON_TOKEN` is set |
| `POST /daemon/blobs/{hash}` | public | raw bytes, addressed by their SHA-256, with `?repository=OWNER/NAME` (the repository only attributes a quarantine); a 404 until `MEK_DAEMON_TOKEN` is set |
| `POST /daemon/changes` | public | a change manifest; `checking` in the answer says whether the pipeline runs on it; a 404 until `MEK_DAEMON_TOKEN` is set |
| `POST /daemon/provenance/records` | public | a hook's signed edit record; answers its index, whether a proof proved it, and its receipt. A 404 until `MEK_DAEMON_TOKEN` and `MEK_PROVENANCE_KEY` are set |
| `GET /daemon/provenance/checkpoint` | public | the provenance log's signed checkpoint and public key; the daemon token, as above |
| `GET /daemon/provenance/receipts/{index}` | public | an entry's receipt in the current checkpoint; the daemon token, as above |
| `GET /daemon/local/{owner}/{repo}/keys/{key}` | public | whether an answer signed with this public key (64 hex digits) would count: the key's name, the `trust` and `packages` settings and this mek's tools; the daemon token, and a 404 as below |
| `POST /daemon/local/{owner}/{repo}/pulls/{number}` | public | a job's answer from the owner's machine: a reseetz check receipt signed by a key in `MEK_LOCAL_SIGNERS` (the owner's and their agents'), with that key's signature over the pull request in `Mek-Pull-Signature`, kept for that pull request; a 404 until `MEK_DAEMON_TOKEN`, `MEK_LOCAL_SIGNERS` and `DATABASE_URL` are set |
| `GET /machine/jobs/{id}` | public | a machine's job spec (`mek_machines::job`), for the job's own token (an HMAC of its id); a 404 for any other token or an unknown job, and until `MEK_MACHINE_SECRET` is set |
| `GET /machine/seats/{machine}` | public | which job a reused machine (a warm slot or a spare) was started for, with that job's token and spec, for the machine's own token (an HMAC of its id); a 404 as above |
| `POST /machine/jobs/{id}/log` | public | the next piece of the job's log, at most 256 KiB; the job's token, as above |
| `POST /machine/jobs/{id}/report` | public | the job's end: how it ended, its exit code, a summary and each phase's time; the first report counts. The job's token, as above |
| `GET /machine/jobs/{id}/blobs/{hash}` | public | a box job's overlay file, by its SHA-256, only when the job's spec names it; the job's token, as above |
| `GET /api/v1/box/login` | public | the GitHub App's client id, for `mek box login`'s device flow with GitHub; a 404 until `MEK_GITHUB_CLIENT_ID` and boxes are set |
| `POST /api/v1/box/token` | public | `{"github_token": "..."}`, the App's user token from that flow: mek asks GitHub whose it is, keeps it nowhere, and answers a box token for that login and GitHub's id for it, good for 30 days; rate-limited, a 404 as above |
| `POST /api/v1/box/runs` | public | `{"manifest": ..., "argv": [...], "size": "16x", "limit_secs": 1800, "network": "full"}`: run a command on the repository's box over the manifest's files ([docs/boxes.md](docs/boxes.md)); the daemon token, or a developer's box token whose GitHub role the repository's `boxes` setting allows; a 404 until `MEK_DAEMON_TOKEN`, `MEK_BOXES` and machines are set |
| `GET /api/v1/box/runs/{id}/log` | public | the run's log from `?from=N`, held up to 8 s for more, and its end when it has one; a 503 while a new mek takes over; the daemon token, or the box token of the developer who started it |
| `POST /runner/claim` | public | a runner asks for work: `{"free": n, "running": [ids]}`, held up to 25 s (less than the request timeout), answered with a job's id and environment and the jobs to stop; the runner's token (`Bearer name:hmac`), and a 404 for any other, and until `MEK_RUNNER_SECRET` and `MEK_RUNNERS` are set |
| `GET /api/owners/{owner}/settings` | public | every setting of a tenant, its value and the layer that decided it; a bearer token from `MEK_API_TOKENS`, or an account's from `mek auth login`, with a role in the tenant; a 404 until `MEK_API_TOKENS` is set |
| `GET /api/owners/{owner}/access` | public | which accounts have a role in the tenant, and the latest changes ([docs/accounts.md](docs/accounts.md#roles-in-a-tenant)); for its admin, never an agent. A 404 without `MEK_API_TOKENS` and `MEK_ACCOUNTS=open` |
| `PUT, DELETE /api/owners/{owner}/access/{account}` | public | `{"role": "maintain"}` gives a verified account a role in the tenant, `DELETE` takes it away; the same |
| `GET /api/owners/{owner}/settings/log` | public | the tenant's audit log, its repositories' included, newest first (`?limit=`, at most 100); the same token |
| `GET, PUT, DELETE /api/owners/{owner}/settings/{key}` | public | one setting; `PUT {"value": "..."}` stores it for the tenant, `DELETE` removes it. Changing needs `maintain`, `admin` or an agent's `settings:write` |
| `GET /api/repos/{owner}/{repo}` | public | whether mek's git mirror of a repository of `MEK_GITHUB_REPOSITORIES` is there and current, its last push and fetch and its size ([docs/hosting.md](docs/hosting.md#git-mirrors)); a person's token from `MEK_API_TOKENS` with a role in the tenant, never an agent's. A 404 without `MEK_GIT_DIR` and `MEK_API_TOKENS` |
| `GET /api/repos/{owner}/{repo}/issues` | public | a page of the issues, as the app's above, for `mek issue list`: a token from `MEK_API_TOKENS` or `mek auth login`, a person's with any role in the tenant or an agent's with `issues:read`, for a repository of `MEK_GITHUB_REPOSITORIES`; an agent is told only the number, state and author of one from outside that no maintainer accepted. A 404 without `MEK_API_TOKENS` and the GitHub App |
| `GET /api/repos/{owner}/{repo}/issues/{number}` | public | one issue, for `mek issue view`; as above |
| `GET /api/repos/{owner}/{repo}/settings` | public | every setting of a repository, as for a tenant |
| `GET /api/repos/{owner}/{repo}/settings/log` | public | the repository's audit log, newest first |
| `GET, PUT, DELETE /api/repos/{owner}/{repo}/settings/{key}` | public | one setting of the repository; set and remove as for a tenant |
| `GET /api/owners/{owner}/limits` | public | a tenant's monthly spending limits, for machines and for boxes, and this month's sums; a person's token from `MEK_API_TOKENS` with `maintain` or `admin`, never an agent's |
| `PUT /api/owners/{owner}/limits/{of}` | public | `{"limit_cents": N, "warns": false}` sets the limit of `machines` or `boxes`; a person's token with `admin`, never an agent's ([docs/hosting.md](docs/hosting.md#monthly-limits)) |
| `GET /api/owners/{owner}/limits/{of}/log` | public | who changed that limit, when, from what to what, newest first; as for reading it |
| `GET /api/owners/{owner}/people` | public | everyone with a level in the tenant, agents' own levels included ([docs/platform.md](docs/platform.md)); a bearer token from `MEK_API_TOKENS` whose holder is a maintainer or an owner, else a 403 that says nothing more; a 404 until it is set |
| `GET, PUT /api/owners/{owner}/people/{who}` | public | one person's level and their agents'; `PUT {"level": "vetted"}` changes it, by a maintainer or the owner above both the old and the new level, never their own (nobody is made the owner this way: the first is who installed the App, and a transfer moves it), the change in the action log; a person sets their own agent's level up to their own |
| `PUT /api/owners/{owner}/people/{who}/agents/{agent}` | public | an agent's own level, `{"level": "..."}`, never above its person's; the same rules and log; lowering a person lowers their agents |
| `GET, DELETE /api/owners/{owner}/people/{who}/limit` | public | whether the 24-hour limit of a vetted person's report runs on someone and until when, for them (never who reported) and for a maintainer (who did); `DELETE` lifts it, a maintainer's, in the action log ([docs/vouching.md](docs/vouching.md#the-limit)) |
| `GET /api/owners/{owner}/people/{who}/log` | public | the changes of a level, newest first (`?agent=`, `?limit=`), for a maintainer |
| `POST /api/owners/{owner}/actions/{id}/undo` | public | reverse a change of level while nothing has changed it since, by a person above both levels, never for themselves |
| `GET, PUT, DELETE /api/owners/{owner}/transfer` | public | the open transfer of the org's ownership, seen by the owner and the person named; `PUT {"to": "sam"}` starts one to a maintainer, `DELETE` withdraws it, by the owner with an `admin` token, a person and never an agent; anyone else gets the same 403 that says nothing of the tenant, the transfer or the person ([docs/platform.md](docs/platform.md)) |
| `POST /api/owners/{owner}/transfer/accept` | public | the person named accepts: they become the owner and the old owner a maintainer, in one transaction; a person's token of `maintain` or more, never an agent's, else the same 403 |
| `POST /api/repos/{owner}/{repo}/vouches` | public | `{"about": "...", "reason": "..."}`: a person who is vetted or above vouches for another in the repository; an agent never does ([docs/vouching.md](docs/vouching.md)) |
| `POST /api/repos/{owner}/{repo}/reports` | public | `{"about": "...", "reason": "..."}`: anyone with a token (or an agent with a writing grant, about someone but its own person) reports another, saying why, and is told it was received; a vouched reporter's is read by maintainers, any other goes to the queue; one standing statement per author and person, at most 50 reports by one in a repository and 100 in a tenant, only for repositories mek serves |
| `GET /api/repos/{owner}/{repo}/queue` | public | the queued reports, newest first (`?limit=`, `?cursor=`, answered with `next`), for a maintainer or the owner, never an agent; nothing surfaces them by itself |
| `GET /api/repos/{owner}/{repo}/people/{who}/statements` | public | what was said about a person there, newest first (`?limit=`, `?hidden=true`, `?cursor=`), for a maintainer, never an agent |
| `POST /api/repos/{owner}/{repo}/statements/{id}/retract` | public | the author retracts their statement; it stays, marked |
| `POST /api/repos/{owner}/{repo}/statements/{id}/hide` | public | a maintainer hides a report, never one about themselves; it stays stored and the action log keeps who |
| `POST /api/repos/{owner}/{repo}/statements/{id}/unhide` | public | a maintainer shows a hidden report again |
| `GET /api/repos/{owner}/{repo}/statements/{id}/log` | public | who hid or showed a statement, newest first, for a maintainer |
| `GET, POST /api/repos/{owner}/{repo}/requests` | public | strangers' requests ([docs/requests.md](docs/requests.md)): `POST {"title": "...", "body": "..."}` from anyone, no token, kept for a repository of `MEK_GITHUB_REPOSITORIES` whose tenant `MEK_API_TOKENS` names; `GET` lists them (`?limit=`, `?before=NEXT`) to a person with `maintain` or `admin`, never to an agent, and tells an admin how many there is room for. A 404 until `MEK_API_TOKENS` is set |
| `POST /api/repos/{owner}/{repo}/requests/delete` | public | hides requests, for the same people: `{"ids": [1]}`, `{"before_ms": N}` or `{"all": true}` answers how many and a `confirm`; sent again with it, it deletes exactly those, or nothing and a 409 |
| `GET /api/repos/{owner}/{repo}/requests/deleted` | public | the deleted requests: all to an admin, and to a maintainer those they can still take back |
| `POST /api/repos/{owner}/{repo}/requests/deletions/{id}/skip` | public | ends the time in which the maintainer can take a deletion back; an admin |
| `POST /api/repos/{owner}/{repo}/requests/{id}/removal` | public | asks to remove a request's text for good (`{"exception": "secret-purge"}` or `"legal-takedown"`); an admin, never an agent ([docs/requests.md](docs/requests.md#removing-a-requests-text)) |
| `POST /api/repos/{owner}/{repo}/requests/removals/{id}/{step}` | public | `confirm` (who asked), `override` (ends the wait), `cancel` or `complete` (removes the request) a removal; an admin |
| `POST /api/repos/{owner}/{repo}/requests/deletions/{id}/undo` | public | restores what a deletion hid, or hides again what a restoring showed: who did it, for 7 days after a deletion, and an admin always |
| `GET /api/repos/{owner}/{repo}/agents/events` | public | what agents said of a repository, from `?after=N` on, oldest first, with `next` to ask from (`?limit=`, `?kind=`, `?about=`; [crates/mek-agents](crates/mek-agents/README.md)); a token from `MEK_API_TOKENS`, a person's or an agent's with `agents:read` or `agents:write`, for a repository of `MEK_GITHUB_REPOSITORIES`; a 404 until it is set |
| `GET /api/repos/{owner}/{repo}/agents/claims` | public | who is working on what now; the same token |
| `PUT, DELETE /api/repos/{owner}/{repo}/agents/claims/{subject}` | public | `PUT {"minutes": 30, "note": "..."}` claims `red-main` or `gh-42` (`issue-42`, its name before, means the same), one holder at a time, else a 409 that names them; `{"claim": ID}` renews it, `DELETE ?claim=ID` releases it. `agents:write`, or a person's `write` or more |
| `POST /api/repos/{owner}/{repo}/agents/reviews` | public | `{"pull": 1, "commit": "...", "decision": "ship", "summary": "...", "findings": []}`: a review of a pull request at a commit; decides nothing yet; as for a claim |
| `POST /api/repos/{owner}/{repo}/agents/verdicts` | public | `{"commit": "...", "name": "...", "conclusion": "pass", "summary": "..."}`: a check an agent made of a commit; decides nothing yet; as for a claim |
| `GET /api/sessions` | public | your app sessions, newest first ([docs/sessions.md](docs/sessions.md)): what each window showed, to pick up where you left off; a person's token from `MEK_API_TOKENS` or an account's from `mek auth login`, never an agent's; a 404 until `MEK_API_TOKENS` is set |
| `GET, PUT /api/sessions/{id}` | public | one session; `PUT {"client": "web", "session": "..."}` keeps a window as it is now, checked strictly; the same token |
| `GET /account` | public | the account pages, as `/account/` |
| `GET /account/` | public | mek's account pages ([docs/accounts.md](docs/accounts.md#pages)): the security settings when signed in, else sign-in. One page and its own script and style, over `/api/account`; a strict Content Security Policy and no `Referer`. With `MEK_ACCOUNTS=on`, these pages and every `/api/account` route answer only an admin signed in through Cloudflare Access (403 to anyone else), and are a 404 without Access; with `open` they answer anyone. A 404 until `MEK_ACCOUNTS` is set |
| `GET /account/{*page}` | public | the same page, which draws `signin`, `signup`, `forgot`, and the mailed links' `verify` and `reset` |
| `GET /account/account.css` | public | the account pages' style sheet |
| `GET /account/account.js` | public | the account pages' script: no library, nothing from another origin |
| `GET /api/account` | public | the signed-in account ([docs/accounts.md](docs/accounts.md)): its id, address, whether it is verified, whether two-factor is on, recovery codes left, sudo mode and `term` (`change-request`, `pull-request`, or `null` until picked), from the session cookie; 401 without one. A 404 until `MEK_ACCOUNTS=on` |
| `POST /api/account/signup` | public | `{"email": "...", "password": "..."}`, and optionally `"term"`, what the person calls a proposed change (`change-request` or `pull-request`), makes an account, unverified, and mails a link that verifies it; 202 whether or not the address had one, whose owner is mailed instead. JSON from mek's own origin only, rate-limited per network |
| `POST /api/account/signin` | public | the same body: the account and a `__Host-mek_session` cookie (`Secure`, `HttpOnly`, `SameSite=Lax`), or 401 that never says which part was wrong; rate-limited per network and per address |
| `POST /api/account/signin/code` | public | `{"code": "..."}`: with two-factor on, the second step of a sign-in, from an authenticator app or a recovery code, with the `__Host-mek_challenge` cookie `/signin` set; 5 tries a minute per account |
| `POST /api/account/signout` | public | ends the cookie's session on the server and clears the cookie |
| `POST /api/account/sudo` | public | `{"password": "..."}` or `{"code": "..."}`: sudo mode for this session for 2 hours, which the two-factor changes ask for (403 `sudo` without it) |
| `POST /api/account/term` | public | `{"term": "change-request"}` or `"pull-request"`: what the signed-in person calls a proposed change, which the app's labels say (204); no sudo mode, as it is a preference |
| `GET /api/account/app-sessions` | public | the app windows kept for the signed-in account, newest first ([docs/sessions.md](docs/sessions.md)); the browser's cookie only |
| `POST /api/account/app-sessions/{id}` | public | `{"client": "web", "session": "..."}`: keeps the app's window as it is now, checked strictly; at most 20 per account |
| `POST /api/account/2fa/totp` | public | a new authenticator app secret, its `otpauth://` URI and that URI as a QR code's rows (`"qr"`), in sudo mode; 501 without `MEK_ACCOUNTS_KEY` |
| `POST /api/account/2fa/totp/confirm` | public | `{"code": "..."}` from that secret: two-factor on, and ten recovery codes, shown once |
| `POST /api/account/2fa/recovery` | public | ten new recovery codes in place of the old, in sudo mode |
| `POST /api/account/2fa/off` | public | two-factor off, in sudo mode |
| `GET /api/account/passkeys` | public | the signed-in account's passkeys: id, name, when added and last used |
| `POST /api/account/passkeys/options` | public | in sudo mode, the options for `navigator.credentials.create()` (ES256 or Ed25519, a discoverable credential, user verification, no attestation); 501 without a public address |
| `POST /api/account/passkeys/add` | public | `{"credential": <the browser's toJSON()>, "name": "..."}` in sudo mode: the new passkey (201); 20 per account |
| `POST /api/account/passkeys/remove` | public | `{"id": "..."}` in sudo mode: 204, or 404 |
| `POST /api/account/passkey/challenge` | public | `{"for": "signin" \| "code" \| "sudo"}`: the options for `navigator.credentials.get()`, for a sign-in without a password (rate-limited per network), the second step of one with (its challenge cookie) or sudo mode; good for 5 minutes, once |
| `POST /api/account/passkey/signin` | public | `{"credential": <the browser's toJSON()>}`: a session from a passkey that verified its person, with no code asked. `/signin/code` and `/sudo` take `{"passkey": ...}` too |
| `GET /api/account/sessions` | public | the signed-in account's sessions: an id, the device's label (`"Firefox on macOS"`), the network, when it started and was last used, and which is the asking one |
| `POST /api/account/sessions/end` | public | `{"id": "..."}`: ends that session (204), or 404 |
| `POST /api/account/sessions/end-others` | public | ends every session of the account but the asking one: `{"ended": n}` |
| `GET /api/account/events` | public | the signed-in account's security log, newest first, the latest 100 of 90 days: sign-ins, wrong passwords (those in a row as one entry, with `count` and `first`), sign-outs, ended sessions and security changes, with the network and device |
| `POST /api/account/delete` | public | `{"confirm": "<the account's address>"}` in sudo mode: deletes the account and everything kept for it, mails the owner and clears the cookie (204); 400 `confirm` if the address differs |
| `POST /api/account/device/code` | public | `{}`: starts a command line's sign-in (RFC 8628): a `device_code` it keeps, a `user_code` such as `BCDF-GHJK` its person approves at `/account/device`, good for 15 minutes, and the `interval` to poll at. JSON, rate-limited per network |
| `POST /api/account/device/token` | public | `{"device_code": "..."}`: once approved, the command line's own session (`access_token`), given once; until then 400 `authorization_pending`, `slow_down`, `access_denied` or `expired_token` |
| `POST /api/account/device/lookup` | public | `{"user_code": "..."}`: the waiting sign-in with that code, its device and network, for the signed-in person to decide on; 404 `no_code` |
| `POST /api/account/device/decide` | public | `{"user_code": "...", "approve": true}`: approves the sign-in for this account, in sudo mode, or denies it (204); 404 `no_code` |
| `POST /api/account/device/signout` | public | with the command line's token as `Authorization: Bearer`: ends that session (204). A command line's token works as a bearer token only, and a browser's cookie never as one |
| `POST /api/account/verify` | public | `{"token": "..."}` from the link mek mailed at sign-up: the address is verified (204), or 400 `bad_link` for a link that is wrong, used or over a day old |
| `POST /api/account/verify/resend` | public | mails the signed-in account a new verification link (202); 3 mails per address per 20 minutes |
| `POST /api/account/reset/start` | public | `{"email": "..."}`: 202 whether or not the address has an account; if it has, a reset link good for an hour is mailed to it. Rate-limited per network and per address |
| `POST /api/account/reset` | public | `{"token": "...", "password": "..."}`: the new password, every device signed out and the owner mailed; it signs no one in, so two-factor still asks for its code |
| `GET /repos/{owner}/{repo}/commits/{ref}/check-runs` | public | a commit's checks from mek's runs, in GitHub's shape ([docs/github-api.md](docs/github-api.md)); a token from `MEK_API_TOKENS` with a role in the tenant. Answers 501 until it and `DATABASE_URL` are set |
| `GET /repos/{owner}/{repo}/commits/{ref}/status` | public | the same checks as GitHub's combined status; the same token |
| `GET /{owner}/{repo}/info/refs` | public | `git clone` and `git fetch` of a repository of `MEK_GITHUB_REPOSITORIES` from mek's git mirror, in protocol v2 (`?service=git-upload-pack`; `{repo}` is `name.git` or `name`); a person's token from `MEK_API_TOKENS` with a role in the tenant, as the password of basic auth ([docs/hosting.md](docs/hosting.md#clone-and-fetch)); errors are plain text, which git shows. A 404 until it and `MEK_GIT_DIR` are set |
| `POST /{owner}/{repo}/git-upload-pack` | public | one command of that protocol, `ls-refs` or `fetch`; the same token |
| `GET /repos/{owner}/{repo}` | public | a configured repository in GitHub's shape, read from GitHub ([docs/github-api.md](docs/github-api.md#repository-reads)); a person's token from `MEK_API_TOKENS` with a role in the tenant, never an agent's. This and the rows below answer 501 until it, `DATABASE_URL` and the GitHub App are set |
| `GET /repos/{owner}/{repo}/branches/{*branch}` | public | one branch and the checks it requires; the same token |
| `GET /repos/{owner}/{repo}/commits/{ref}` | public | one commit with its files, without the `email` of its author and committer; the same token |
| `GET /repos/{owner}/{repo}/commits/{ref}/pulls` | public | the pull requests a commit is in; the same token |
| `GET /repos/{owner}/{repo}/compare/{*range}` | public | what `BASE...HEAD` changed; the same token |
| `GET /repos/{owner}/{repo}/contents` | public | the top directory; the same token |
| `GET /repos/{owner}/{repo}/contents/` | public | the same |
| `GET /repos/{owner}/{repo}/contents/{*path}` | public | a file or a directory (`?ref=`), the file's bytes with `Accept: application/vnd.github.raw`; the same token |
| `GET /repos/{owner}/{repo}/git/trees/{*ref}` | public | a tree (`?recursive=1`); the same token |
| `GET /repos/{owner}/{repo}/pulls` | public | the pull requests (`?state=`, `?head=`, `?base=`, `?per_page=`, `?page=`); the same token |
| `GET /repos/{owner}/{repo}/pulls/{number}` | public | one pull request; the same token |
| `GET /repos/{owner}/{repo}/pulls/{number}/{list}` | public | its `files`, `commits`, `reviews` or `comments`, and 501 for any other list; the same token |
| `GET /app/` | public | the app's web build (Rune, one WebAssembly chunk per surface), with sample data; a 404 unless `mek serve --app-dir` names it |
| `GET /app/{*path}` | public | a file of that build, or a route of the app, which its page draws; the same. Both only for an admin with Cloudflare Access configured, as `/` |

A blob or manifest erk finds a secret in is quarantined by reference and answered 422 `quarantined`; one it can't scan is answered 503 `scan_failed`. Nothing of either is stored ([docs/hosting.md](docs/hosting.md#the-daemon-intake)).
| `GET /readyz` | internal | asks the database; 503 once shutdown starts |
| `GET /mirrors` | internal | the same as `GET /api/app/mirrors`; a 404 without `MEK_GIT_DIR` |
| `GET /metrics` | internal | Prometheus text: request counts and latency per route (and job counters with `--jobs`) |
| `POST /jobs/ping` | internal | `{"message": "..."}`: adds a `ping` job and wakes the runner in memory (`mek jobs ping`); only with `--jobs` |

Errors use one envelope: `{"error": {"code": "...", "message": "..."}}`.

## The fast loop

```bash
cargo c        # alias: check --all-targets: no codegen, no link
cargo t        # alias: nextest run --features mek/postgres (the data layer on pgmem)
cargo lint     # alias: clippy --all-targets -D warnings
make tools     # CI's tools as prebuilt binaries
scripts/prepush.sh  # before pushing: CI's commands for what you changed, fastest first
```

More: [docs/development.md](docs/development.md). CI and what it leaves out:
[docs/ci.md](docs/ci.md). The second build, with Bazel: [docs/bazel.md](docs/bazel.md).

## License

Licensed under the [Functional Source License, Version 1.1, ALv2 Future License](LICENSE-FSL.md)
(FSL-1.1-ALv2): the source is available, you may use it for anything except a competing service, and
each version becomes Apache-2.0 two years after its release. Unless you explicitly state otherwise, any
contribution intentionally submitted for inclusion in this project by you is licensed the same way.
