# Boxes

A box is a Fly machine of up to 16 CPUs that mek keeps for a developer's repository: build and test
compute-heavy Rust there instead of on a laptop, with `target/` and the cargo home kept between runs.
The design, with Fly's prices and simee's size, is epic
[#282](https://github.com/tinkworks/mek/issues/282); what is built here is #277, #278 and #279.

```bash
mek box login                 # once: approve a code on GitHub
mek box run -- cargo test --workspace
mek box run --size 16x-64gb --limit 45m -- cargo build --release
```

## What a run does

1. `mek box run` scans the worktree the way `mek daemon` does, against the merge-base of `HEAD` with
   its upstream (else `origin/HEAD`): only the files that differ from what GitHub already has are
   named, and only the blobs mek's server doesn't hold are sent. erk scans them first and a finding
   holds the run.
2. `POST /api/v1/box/runs` records that manifest, then books the repository's box: a warm slot
   (`box:<owner>/<name>`) with its own volume, on the tenant's box limit (`box:<owner>`), apart from
   CI's. A run waits for the box's slot, never taking a clean machine, for at most 5 minutes
   (`fly::SLOT_LIMIT`, [machines.md](machines.md)); past that it has no machine and says no slot came.
3. On the machine, `mek job` fetches the base commit's tarball from GitHub, writes the overlay over
   it (`GET /machine/jobs/{id}/blobs/{hash}`, 16 at a time, every blob's SHA-256 checked before
   anything is written; never through a symlink, never under `.git`), and runs the command.
4. The command sees the system packages the repository's [`packages` setting](settings.md#packages) names, as its jobs do.
   It runs as the `job` user with the network on (the owner's decision on #279; CI jobs stay
   offline), but never Fly's private network, where mek, grotz and other tenants' machines are: before the switch
   to `job`, `mek job` adds policy routing rules for that user's uid alone (`ip -6 rule ... uidrange`) that make
   every `fdaa::/16` address unreachable but Fly's resolver on port 53. `mek job` itself, as root, still reaches
   mek. A Linux host where `mek job` is root but can't run the command as `job` refuses the run. `--net` asks for
   less ([Network tiers](#network-tiers)).
5. The command line follows the log with `GET /api/v1/box/runs/{id}/log?from=N`, which waits up to
   8 s for more, and exits with the command's code (125 when the end is unknown).

## Over a deploy

A run goes on while mek is replaced ([#387](https://github.com/tinkworks/mek/issues/387)): its machine works on, `mek job`
keeps the log and the report until a mek takes them (3 minutes), and `mek box run` asks again for up to 5 minutes.
Postgres has a row for each run (`mek_box_run`): what was asked for, the key of the log as the stopping mek hands it over
(the log itself is [in object storage](hosting.md#logs), or in the row when that doesn't take it), the machine's report, kept before the machine is told it was taken, and how the run ended. The next mek reads the rows once
[it may act](hosting.md#handover), takes the machine over under the same booking and answers the follower from the byte it
was at; until then it answers 503, not `no_run`.

- **A command never runs twice.** A run whose machine ended with no report taken ends as `none` (exit 125). One that had
  no machine yet starts after the deploy, if it was asked for less than 10 minutes before.
- **A mek that crashes** hands no log over: the output so far is lost, which the command line says, and the run goes on
  when the same machine starts mek again. Another machine waits 3 minutes before it takes over, as long as `mek job`
  waits, so the run may then end with no result.
- **What is stored** is masked first, by what masks a job's log ([machines.md](machines.md)). The output is masked in
  place, a `*` for each byte of a secret, so the follower goes on at the same byte. Until a deploy a developer sees their own
  output as it is; what they read from the mek after it has stars for what came before, also for the word and the rest
  of the line that the deploy cut, as either may be part of a secret. Output that erk can't scan, or that mek has no
  time for (1.5 s when a report comes or mek stops), is stored as stars.
- **A command that may hold a secret isn't stored at all.** Its run goes on over a deploy, but one that had no machine yet
  doesn't start after it.
- **For how long**: the command until the run ends, and its output for 7 days after, or for an hour when it is in Postgres.
  The row is dropped when the next run starts or the next mek does, never on a timer. An hour after its end a run leaves
  mek's memory; who asks for it later gets it from object storage, if it is theirs.
- Without a database nothing is kept, and a restart still loses the runs.

## Network tiers

`mek box run --net <tier>` (#288), `full` by default (the owner's decision on #279):

| Tier | The command reaches |
| --- | --- |
| `offline` | loopback only, as a CI job |
| `registries` | HTTPS (443) to the package hosts in `mek_machines::net::REGISTRIES`: crates.io and its index and static hosts, static.rust-lang.org, PyPI, npm, Maven Central, Google Maven and dl.google.com, the Go proxy and sum database |
| `source` | `registries` plus `SOURCE`: github.com, codeload, objects and raw.githubusercontent.com, gitlab.com |
| `full` | the internet, never Fly's private network |

Under `registries` and `source` the command has a network namespace with only loopback, where `mek tool bridge`
listens on `127.0.0.1:3128` and relays to a unix socket that `mek job` serves from outside: an HTTPS proxy that
answers only `CONNECT host:443` for a listed host (no case, one trailing dot, never a subdomain), resolves the name
itself, and connects only to a public address, so a listed name that resolves inward is refused too. `HTTPS_PROXY`,
`HTTP_PROXY` and `ALL_PROXY` point there (cargo, git, curl, pip and npm read them); the command has no resolver of
its own, so a name off the list is never even looked up for it. When the command ends, the log gets one line a host:
connections, KB in and out, and time open, and how many were refused.

Not yet: `services` (hosts and ports a tenant lists in its settings), a tenant's default tier, and the shaping knobs
(bandwidth, egress bytes, connections a second).

## Bazel on a box

With grotz configured (the repository's tenant has a `grotz` setting and `MEK_GROTZ_ROOT` is set, or else `GROTZ_APP` and `GROTZ_KEY` are: [machines.md](machines.md#the-remote-cache)), a box run reads grotz as Bazel's remote cache, as the repository's
pull requests do (#281): `mek job` serves the cache's socket (`~/.mek-cache.sock`), adding grotz's key outside the
command, and writes `~/.bazelrc` with `build --remote_cache=grpc://mek-cache --remote_proxy=unix:...
--remote_upload_local_results=false`, so a plain `mek box run -- bazel test //...` reads what CI and main built and
never writes an action result. When grotz doesn't answer, or isn't configured, mek's earlier rc is taken away and
Bazel builds without a cache. Remote execution waits on #264.

## Where the time goes

`mek box run --trace` prints the run as a tree whose root is its wall time (#280): the command line's `diff`, `scan`,
`upload` and `ask`, then `wait`, which holds mek's `start` (booking and the provider's calls, by kind), the `machine`
(its report's `spec`, `fetch` with `source` and its `overlay`, `ready`, `restore`, `download`, `save`, and the
`command`) and `settle`. Every span with children ends with an `unattributed` line, what its children don't cover:
the machine's boot and its report's way back under `machine`, the log's way back under `wait`. So the tree always
sums to the wall time, and a slow step shows up by name.

## Who may

A developer signs in with `mek box login` (#284): GitHub's device flow for mek's App, approved on GitHub's own page.
The App's user token goes to mek once, in `POST /api/v1/box/token`; mek asks GitHub whose it is (one `GET /user`),
keeps it nowhere, and answers a box token for that login and GitHub's numeric id for it, good for 30 days,
signed with an HMAC under `MEK_MACHINE_SECRET` with a prefix of its own, so it is never a job's or a machine's token. The command line keeps it
in `box-hosts.toml` beside `mek auth`'s `hosts.toml`, a file only its user can read. `MEK_DAEMON_TOKEN`, when set, wins:
the operator runs every box and follows every run.

At every run mek asks two things before it books anything:

1. The repository's `boxes` setting ([settings.md](settings.md)): `off` (the server's default), `maintain` or `write`,
   set for a tenant or one repository, audit-logged, never by a commit's trailer. A tenant turns boxes on with
   `mek settings set boxes write --owner <owner>`.
2. The person's role in the repository, from GitHub now (one call with the App's installation token, for the login, whose
   answer must be for the token's id): `admin` and `maintain` pass `maintain`; those and `write` pass `write`. A custom role, `triage`, `read` or a stranger never
   does. Someone who loses write access can't start another run.

A person is identified by the id; the login is shown, and GitHub is asked with it. After a change of login, `mek box login`
again. A token from before tokens had the id is refused with a 401 that says to sign in again. It opens one thing: the log of
a run that its login started without an id and that was going on when a mek took it over, for 24 hours from then, so that
a `mek box run` gets its result over that deploy.

A developer follows only their own runs; another's is answered as one that doesn't exist. A token's blob uploads go
through the daemon's blob routes, scanned with erk as the daemon's are; a box token opens nothing else of the daemon's.

## Limits

| | |
| --- | --- |
| Sizes | `8x` (performance, 16 GB), `16x` (32 GB), `16x-64gb`, `16x-128gb` (`mek_machines::money::BOXES`) |
| Time | 30 minutes by default, at most 60 (`--limit`) |
| Overlay | at most 1000 files, 4 MiB each (`mek_machines::job::MAX_OVERLAY`, `MAX_BLOB`) |
| Command | at most 256 arguments, 64 KiB |

## Setting up

`MEK_BOXES=owner/name=gb` names the repositories with a box and the size of each volume;
each tenant's monthly box limit is in mek's database ([hosting.md](hosting.md#monthly-limits)). A
volume is booked every month whether or not it is used: 100 GB is $15.

Not yet: a box per developer (today a repository's developers share its box, one run at a time), remote execution for Bazel (#264), and stopping a run with Ctrl-C.

## Measured

simee at `4e5dbd787` on 2026-12-19 (#276), from a Mac with `mek box run` against mek on Fly (iad), one run of each,
cost as mek's ledger booked it. Wall time is the command line's, from `mek box run` to its exit; command time is the
command alone on the machine.

| Run | Box | Wall | Command | Cost |
| --- | --- | --- | --- | --- |
| `cargo build --workspace`, cold volume | 16x | 171.3 s | 150.7 s | 4¢ |
| the same again, nothing changed | 16x | 6.7 s | 1.5 s | 1¢ |
| one blank line added to `sim-hostclock`'s `lib.rs`, then build | 16x | 68.5 s | 62.1 s | 2¢ |
| `cargo nextest run --workspace` (12,695 passed, 129 skipped; tests 46.6 s, the rest compiling them) | 16x | 149.4 s | 146.4 s | 3¢ |
| build on a volume with part of the output (only `sim-api` and the crates above it compiled) | 8x | 42.5 s | 29.8 s | 1¢ |
| `--net registries`: example.com refused (proxy 403), index.crates.io let through | 16x | 17.8 s | 0.25 s | 1¢ |

Around the command: the machine's start took 1.1 to 4.5 s when one was free and 9.6 to 14.4 s when mek waited for
one; the source 14.5 s the first time on a volume and about 0.5 s after; the diff, upload and booking 1 to 2.5 s
together. A deploy while a run went on cut three runs (2¢ lost), which is the gap that [#387](#over-a-deploy) closed since. That the job user
can't reach Fly's private network was not settled: a route check from inside the job only answered "Permission
denied".
