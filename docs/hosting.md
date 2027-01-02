# Hosting

mek runs as one container on [Fly](https://fly.io), with its database on [Neon](https://neon.tech).

| What | Where |
| --- | --- |
| App | Fly app `mek`, <https://mek.fly.dev>, one `shared-cpu-1x` machine with 1 GB in `iad`, always running ([fly.toml](../fly.toml)) |
| Image | [ci/Dockerfile](../ci/Dockerfile) with the `postgres` feature, put together on Fly's builder from the `mek` that the deploy job compiled ([below](#how-long-a-deploy-takes)) |
| Machine image | [ci/machine/Dockerfile](../ci/machine/Dockerfile): what `mek job` runs a job on ([machines.md](machines.md)); built on Fly's builder by each deploy and pushed to the app's registry as `machine-<commit>` |
| Database | Neon Postgres in AWS us-east-1, next to `iad`. No Fly Postgres |
| Git mirrors | bare repositories under `MEK_GIT_DIR` on the machine's own disk, a cache of [what is kept in object storage](#the-mirrors-in-object-storage) (`MEK_GIT_BUCKET`) ([below](#git-mirrors)); no volume |
| Health | Fly asks `/healthz` every 15 s. It answers without asking the database; [503 while it warms up](#handover) |
| Deploys | [deploy.yml](../.github/workflows/deploy.yml), after CI passes on a push to main |

## What a stranger can reach

| Address | What | Who |
| --- | --- | --- |
| `https://mek.fly.dev/` | leads to the app under `/app/`; without the app, a page that says what this is | anyone; only an admin signed in through Cloudflare Access once it is configured ([access.md](access.md)) |
| `/admin/`, `/app/`, `/limits/`, `/runs/` | who is signed in; the app; each tenant's monthly limit and spending; mek's newest runs with their jobs, times and, for a job a machine ran, where its time went | only an admin signed in through Cloudflare Access; `/admin/`, `/limits/` and `/runs/` are a 404 without it ([access.md](access.md)) |
| `/auth/github/*`, `/api/app/github*` | signing an admin in to GitHub to act as themselves ([access.md](access.md#acting-as-yourself-on-github)); a 404 before Access and `MEK_GITHUB_ACTIONS_CLIENT_ID` and `..._SECRET` are set | only an admin signed in through Cloudflare Access |
| `POST /api/app/repositories/*/pulls/*/...` | comments, reviews, merges, stack landings, closes and reopens on a configured repository's pull requests, with the signed-in person's own GitHub token ([access.md](access.md#what-they-may-do)) | only such an admin, from mek's own page |
| `/api/app/repositories/*/issues*`, `/api/app/repositories/*/milestones*` | mek's copy of a configured repository's [issues](#the-apps-issues), and its milestones from GitHub | only an admin signed in through Cloudflare Access; a 404 before Access and the GitHub App are set up |
| `https://mek.fly.dev/api/repos/*/issues*` | the same issues, for `mek issue list` and `view`; an agent isn't told the words of one [from outside](issues.md#whose-words-an-agent-reads) that no maintainer accepted; a 404 before `MEK_API_TOKENS` and the GitHub App are set up | whoever has a token for that tenant: a person, or an agent with `issues:read`. Others get a 401, a 403 or a 404 |
| `/account`, `/api/account` | people's [accounts](accounts.md): the pages and their API; a 404 before `MEK_ACCOUNTS` is set | only an admin signed in through Cloudflare Access, a 403 otherwise; anyone with `MEK_ACCOUNTS=open` |
| `https://mek.fly.dev/healthz` | `{"status":"ok"}` | anyone |
| `https://mek.fly.dev/github/webhook` | takes a delivery, once [the GitHub App](#the-first-check) is set up; a 404 before | whoever has the webhook secret: GitHub. Others get a 401 |
| `https://mek.fly.dev/daemon/*` | takes a local `mek daemon`'s blobs and change manifests; a 404 before `MEK_DAEMON_TOKEN` is set | whoever has the daemon token. Others get a 401 |
| `https://mek.fly.dev/machine/jobs/*` | a machine's `mek job` reads its spec and sends its log and report; a 404 before `MEK_MACHINE_SECRET` is set | the job's own token, an HMAC of its id; anything else gets the same 404 as an unknown job |
| `https://mek.fly.dev/machine/seats/*` | a reused machine's `mek job` asks which job it was started for; a 404 before `MEK_MACHINE_SECRET` is set | the machine's own token, an HMAC of its id (a spare started for no job is told so with a 410); anything else gets the same 404 |
| `https://mek.fly.dev/api/owners/*`, `/api/repos/*` | the settings stored for a tenant or a repository, and their audit log ([settings.md](settings.md)); a 404 before `MEK_API_TOKENS` is set | whoever has a token for that tenant; changing needs `maintain`, `admin` or an agent's `settings:write`. Others get a 401 or a 403. The trust ladder and vouches ([platform.md](platform.md), [vouching.md](vouching.md)) are on these paths too, with the lower of the token's role and the person's level: a level changes with `maintain` or `admin`, a statement with `triage` or more |
| `https://mek.fly.dev/api/owners/*/limits` | a tenant's [monthly limits](#monthly-limits) and spending; a 404 before `MEK_API_TOKENS` is set | a person whose token has `maintain` or `admin` in that tenant; changing needs `admin`. Never an agent. Others get a 401 or 403 that names no amount |
| `https://mek.fly.dev/api/repos/*/agents/*` | claims, verdicts, reviews and events of agents ([mek-agents](../crates/mek-agents/README.md)) for a repository of `MEK_GITHUB_REPOSITORIES`; a 404 before `MEK_API_TOKENS` is set | whoever has a token for that tenant: a person, or an agent with `agents:read`; posting needs `write` or `agents:write`. Others get a 401 or a 403 |
| `https://mek.fly.dev/api/repos/*/requests` | `POST` keeps a stranger's request to a repository of `MEK_GITHUB_REPOSITORIES` whose tenant `MEK_API_TOKENS` names, for good, rate-limited and capped per client and per network (the next-to-last `X-Forwarded-For` entry: Fly's proxy appends the client's address, then the app's IP; a call over Fly's private network has neither and counts by its connection's address. Check it with a forged header after a deploy; the counts reset on every deploy) and for all, and capped per repository and tenant ([requests.md](requests.md)); `GET` lists them; the paths under it [delete and restore them](requests.md#deleting-them) | `POST`: anyone, and it answers `received` or why it was refused. The rest: a person with `maintain` or `admin`; an agent's token gets a 403 |
| `https://mek.fly.dev/*/*.git/*` | [`git clone` and `git fetch`](#clone-and-fetch) of a repository of `MEK_GITHUB_REPOSITORIES`, never a push; a 404 before `MEK_API_TOKENS` and `MEK_GIT_DIR` are set | a person with a role in the repository's tenant. Others get a 401, the same for every repository, public and unknown ones too; another tenant's token gets the 404 of an unknown one, an agent's a 403 |
| port 9091: `/metrics`, `/readyz`, `/mirrors` | request counts and latency, push-to-verdict timing; database probe; the git mirrors' state | Fly's private network: its Prometheus, and the owner through `fly proxy 9091 --app mek` |
| port 9091: `POST /jobs/ping` | adds a `ping` job, deduped per message per minute; only with `MEK_JOBS` | the same |

Every other public path is a 404. Without `MEK_INTERNAL_ADDR`, metrics and readiness aren't served
at all.

## How it starts

`mek serve` reads these from its environment. `fly.toml` sets the first three; the rest are Fly
secrets. None has a default that has to be kept secret. The GitHub App's are [below](#the-first-check).

| Variable | What | If unset |
| --- | --- | --- |
| `MEK_ADDR` | address to listen on, public | `127.0.0.1:8080` |
| `MEK_INTERNAL_ADDR` | address for metrics and readiness, not public | they aren't served |
| `MEK_MIGRATE_ON_BOOT` | apply pending migrations before listening | no migrations |
| `DATABASE_URL` | the app's queries: Neon's **pooled** URL | no database |
| `DATABASE_URL_DIRECT` | migrations and the job queue's `LISTEN`: Neon's **direct** URL | `DATABASE_URL` |
| `MEK_DAEMON_TOKEN` | the bearer token the `/daemon/*` routes ask for; no default | the daemon routes are off, and the boot log names `MEK_DAEMON_TOKEN` |
| `MEK_MACHINE_SECRET` | the key that signs each machine job's token (32 characters or more); no default | the machine job routes are off, and the boot log names `MEK_MACHINE_SECRET` |
| `MEK_MACHINE_IMAGE` | the image machines start from; deploy.yml sets it to the one it just pushed; not a secret | no machines start |
| `MEK_APP_KEY` | mek reads nothing from it: deploy.yml sets it to a hash of the web app's inputs (scripts/ci/web-key.sh: every file the `first` and `web` stages copy, less `scripts/ci/web-key.ignore`, and those stages' recipe), and the next deploy with the same key reuses the live image's `/app` instead of building it (`--build-arg APP_FROM`) | the next deploy builds the web app |
| `MEK_GROTZ_ROOT` | the one secret every tenant's grotz key comes from (32 printable characters or more; no default). A tenant's grotz is its `grotz` setting, the name of a `grotz-*` app in mek's own Fly organization, and its key is `HMAC-SHA256(MEK_GROTZ_ROOT, "grotz-key/v1/" + app)` in hex, derived when needed and never stored, logged or returned ([machines.md](machines.md#the-remote-cache), [settings.md](settings.md)). Changing it changes every tenant's key: set the new value on each tenant's app too (`GROTZ_KEY` there), so rotate by bumping `v1` or by a planned reset, never by accident | tenants' grotz is off (a tenant that has one gets no remote cache, never the shared one); `mek serve` starts and the boot log names `MEK_GROTZ_ROOT` |
| `GROTZ_APP`, `GROTZ_KEY` | the fallback grotz, for repositories whose tenant has none: `bazel()`'s remote cache at `<GROTZ_APP>.flycast:8081` over Fly's private network through `mek job`'s proxy ([machines.md](machines.md#the-remote-cache)); the key is a secret, no default | those repositories' `bazel()` jobs build with no remote cache; the boot log names the first missing variable |
| `MEK_CACHE_ENDPOINT`, `MEK_CACHE_BUCKET`, `MEK_CACHE_KEY_ID`, `MEK_CACHE_SECRET`, `MEK_CACHE_REGION` | the S3-compatible bucket (Cloudflare R2: `https://<account>.r2.cloudflarestorage.com`, region `auto`, the default) that keeps `bazel()`'s fetch phase cache ([machines.md](machines.md#the-fetch-phase)) and [the logs](#logs); the key's secret is a secret, no default | every `bazel()` job downloads everything, and Postgres keeps the logs; the boot log names the first missing variable |
| `MEK_CRATE_CACHE` | the repositories, `owner/name` separated by commas, whose crates and git dependencies are kept in the `MEK_CACHE_*` bucket ([machines.md](machines.md#crates-and-git-dependencies)); not a secret; needs that bucket | every clean machine downloads them; a malformed one is logged and counts as unset |
| `MEK_BUILT_DEPS_TRIAL` | the repositories, as `MEK_CRATE_CACHE` has them, whose compiled dependencies main keeps in the `MEK_CACHE_*` bucket and whose pull requests' jobs are run again with them, for mek's log alone ([machines.md](machines.md#compiled-dependencies)); a trial; not a secret; needs that bucket | nothing is kept and nothing runs twice; a malformed one is logged and counts as unset |
| `MEK_GIT_BUCKET`, and optionally `MEK_GIT_ENDPOINT`, `MEK_GIT_KEY_ID`, `MEK_GIT_SECRET`, `MEK_GIT_REGION` | a bucket of the [git mirrors'](#the-mirrors-in-object-storage) own; each of the last four defaults to its `MEK_CACHE_*` value (the region, then, to `auto`); the secret is a secret, no default. Needs `MEK_GIT_DIR` and `DATABASE_URL` | the mirrors are on the machine's own disk only, and each deploy fetches them from GitHub again; the boot log names the first missing or malformed variable |
| `MEK_MACHINE_APP`, `MEK_FLY_API_TOKEN` | the Fly app machines start in, and a token that may create machines there (a secret, no default) | no machines start; the boot log names the missing variable |
| `MEK_BOXES` | boxes: `owner/name=gb` separated by commas (`auto-mobile-oss/simee=100`), one warm slot each with a volume of that size, booked against the owner's box limit every month ([boxes.md](boxes.md)); needs machines and `MEK_DAEMON_TOKEN` | no boxes; `/api/v1/box/*` is a 404 |
| `MEK_GITHUB_CLIENT_ID` | the GitHub App's client id (public; the App's settings, with "Enable Device Flow" ticked): developers sign in for boxes with `mek box login`, and their tokens are signed under `MEK_MACHINE_SECRET` ([boxes.md](boxes.md#who-may)) | only `MEK_DAEMON_TOKEN` runs boxes |
| `MEK_MACHINE_REGION` | the Fly region machines start in | `iad` |
| `MEK_MACHINE_SLOTS` | warm slots: `owner/name=count:gb` separated by commas (`auto-mobile-oss/simee=2:100`); their volumes are booked against the owner's limit every month, each at the plan's size or its size on Fly, the larger; at start, when this and `MEK_BOXES` both name a repository, mek destroys the slots the plan dropped and replaces the volumes of another size ([machines.md](machines.md#warm-slots)) | every job gets a clean machine |
| `MEK_MACHINE_SPARES` | how many stopped machines with no volume mek keeps for jobs with no slot, with the machine image already on their host; made and moved to each new image at start ([machines.md](machines.md#spare-machines)) | a job with no slot gets a new machine, and on a host that never pulled the image waits about 20 s for it |
| `MEK_MACHINE_VOLUME_GB_MAX` | the most GB of warm slots' and boxes' volumes mek keeps on Fly, a whole number: a plan of `MEK_MACHINE_SLOTS` and `MEK_BOXES` over it is refused at start, and no new volume passes it ([machines.md](machines.md#warm-slots)); one that doesn't read leaves no warm slots, and the log names it | no cap |
| `MEK_PROVENANCE_KEY` | the provenance log's signing key, base64 PKCS#8 Ed25519 (`mek hook keygen --key <file>` writes one); a secret, no default | the provenance routes are off, and the boot log names `MEK_PROVENANCE_KEY` |
| `MEK_LOCAL_SIGNERS` | `name=key` entries separated by commas: the Ed25519 public keys (64 hex digits) of the owner and of each of their agents, whose reseetz check receipts count; a bare key is named `owner`, and the name (`a-z`, `0-9`, `-`) is shown in the job's row of the `mek` check as a job's answer from the owner's machine ([design.md](design.md#answers-from-the-owners-machine)); not a secret. Needs `MEK_DAEMON_TOKEN` and `DATABASE_URL` | `/daemon/local/*` is off; a malformed list, or one without the other two, is named in the boot log |
| `MEK_PROVENANCE_NOTARIES` | comma-separated hex public keys of the notaries whose provider proofs count | none: every record is logged as unproven |
| `MEK_API_TOKENS` | the bearer tokens of the settings, [monthly limits](#monthly-limits), trust ladder and vouches, requests, issues, sessions and check routes: entries separated by commas or newlines, each `PRINCIPAL TENANT GRANT TOKEN` ([settings.md](settings.md#who-may-change-them)); a secret, no default | those routes are off, and the boot log names `MEK_API_TOKENS`; a malformed entry is named by its place, never its text |
| `MEK_REQUEST_UNDO_DAYS` | for how many whole days, 1 to 365, a maintainer can take back [deleting a stranger's request](requests.md#deleting-them) | 7 days |
| `MEK_REQUEST_REMOVAL_WAIT_HOURS` | how many whole hours, 1 to 720, a confirmed [removal of a request's text](requests.md#removing-a-requests-text) waits | 24 hours |
| `MEK_ACCOUNTS` | `on` serves sign-up and sign-in to admins signed in through Cloudflare Access, and to nobody without `MEK_ACCESS_*`; `open` serves them to anyone ([accounts.md](accounts.md#who-can-reach-them)); not a secret. Leave it unset until the `MEK_MAIL_*` variables below are set | the `/account` pages and `/api/account*` routes are off, and the boot log names `MEK_ACCOUNTS` |
| `MEK_APP_DIR` | the app's web build, served under `/app/`; ci/Dockerfile builds it into the image and sets `/app` | `/app/` is a 404 |
| `MEK_ACCESS_TEAM`, `MEK_ACCESS_AUD`, `MEK_ADMIN_EMAILS` | Cloudflare Access in front of the pages ([access.md](access.md)) | the pages are public, `/admin/` is off, and the boot log says so |
| `MEK_GITHUB_ACTIONS_CLIENT_ID`, `MEK_GITHUB_ACTIONS_CLIENT_SECRET` | the client id and secret of the second GitHub App, which only acts as people ([access.md](access.md#acting-as-yourself-on-github)); the secret has no default, and changing it ends every sign-in. Needs `MEK_ACCESS_*` and an `https://` `MEK_PUBLIC_URL` | signing in to GitHub is off; the boot log names the missing variable |
| `MEK_ACCOUNTS_KEY` | seals authenticator apps' secrets ([accounts.md](accounts.md)): 32 random bytes in base64 (`openssl rand -base64 32`); a secret, no default. Changing it turns off every account's two-factor in effect, so keep it | two-factor can't be turned on, and an account that has it can't finish signing in; the boot log names `MEK_ACCOUNTS_KEY` |
| `MEK_CHECKS` | `off` stops mek's checks, for when another CI does them: no pull request, merge group, push to main or "Re-run" starts a run, runs left open are ended at the start, and a red main is not bisected. The app, the git mirrors and the record of main's Actions runs go on. Not a secret | mek checks the repositories of `MEK_GITHUB_REPOSITORIES` |
| `MEK_BREACH_CHECK` | `off` stops asking Have I Been Pwned whether a new password is in a known breach ([accounts.md](accounts.md#how-it-is-kept-safe)); not a secret | new passwords are checked |
| `MEK_MAIL_ACCOUNT_ID`, `MEK_MAIL_TOKEN`, `MEK_MAIL_FROM` | mail to people through Cloudflare Email ([accounts.md](accounts.md#mail)): the Cloudflare account's id, an API token that may send email (a secret, no default), and the sender, an address on a domain onboarded in Email Service | no mail: no address can be verified and no password reset; the boot log names the missing variable |
| `MEK_PUBLIC_URL` | the `https://` address that a check's link and the mailed links lead to and passkeys are bound to; not a secret. Changing its host makes every passkey stop working | on Fly, `https://<app>.fly.dev`; elsewhere no mail, no passkeys and no link to the run in a check (which also needs the app, `MEK_APP_DIR`, and an address without a path). `fly.toml` sets `https://mekkee.com` |
| `MEK_MACHINE_URL` | the `https://` address machines and runners fetch a job's spec from and send its log and report to; not a secret. Not the public address behind Cloudflare Access, which answers them with a 302 to its sign-in | the Fly app's own address, else `MEK_PUBLIC_URL` |
| `MEK_PROVENANCE_ORIGIN` | the log's name, in every checkpoint it signs | `mek` |

- **Without `DATABASE_URL`** it logs a warning and answers the health check, so the first deploy can
  come before the database.
- **With it**, it applies pending migrations, asks the database once, then listens. A failed
  migration or an unreachable database stops the boot: the new machine never becomes healthy, the deploy
  fails and the version before keeps serving.
- Migrations hold a session lock, which Neon's pooler doesn't keep. That is why they need the
  direct URL.

## Handover

While a deploy has a new machine serving beside the old one, one row of the database (`mek_holder`) says which
of the two acts. The new one listens and queues deliveries at once, and starts the GitHub worker,
the machines' reconcile and prewarm, box runs (a 503 until then) and background jobs only once the old one has released:
after `SIGTERM`, when its worker, machine dispatch and jobs have stopped writing. Without a database there is no row
and no wait.

- A machine that restarts takes its own row at once (`FLY_MACHINE_ID`), as a `rolling` deploy and a crash do.
- A holder that crashed releases nothing: a new machine asks every second for 3 minutes, then takes over and warns.
  Only a waiting mek asks; there is no heartbeat, so Neon can sleep.
- When the database fails, the waiting mek acts on nothing and keeps asking, every 10 s past the 3 minutes. A
  database without the table (no `MEK_MIGRATE_ON_BOOT`, no `mek migrate up`) keeps it waiting; its log says why.
- **A takeover at the deadline fences nothing.** A new machine that runs for 3 minutes and never passes Fly's
  check takes over while the old one still acts, and the old one never reads the row again. So a deploy that waits
  for health gives up within 2 minutes (`wait_timeout` in fly.toml).
- **A version from before the handover never writes the row.** A new machine beside it takes at once and both act,
  so this has to be live before the deploy strategy changes, and again after a rollback past it.
- A `mek job` asks for its seat and spec for up to 3 minutes, as it does for its report.
- Once the old one has drained its connections it refuses what a job's machine still sends, as for an unknown job. The
  machine keeps it and sends it to the new one. A report it took before that it still has 2 s to store.

A job's log goes on over a handover (#415). The old one keeps what it has of each job without a report in `mek_job_log`,
whole, for at most 3 s and the shortest first, and the new one takes it over before it resumes a run, for at
most 5 s. A new one that stops before a run asks for its job hands that job's log on. A log isn't masked before the job's end, so it is stored encrypted, under a key made from `MEK_MACHINE_SECRET`,
and the new one deletes the rows as it reads them. After a crash, or when the database fails, the log begins with the
first whole line that came after; the job still goes on.

A box run goes on over a handover: once nothing reaches the old one's routes it stores the runs' logs, for at most 3 s and
before it releases, and the new one goes on with them when it holds ([boxes.md](boxes.md#over-a-deploy)). In those 3 s each
run has 1.5 s for masking, then 0.75 s to reach [the logs' bucket](#logs), side by side; a log that isn't there by then goes
to Postgres in the rest.

Before it asks to hold, a new machine fills its git mirrors from object storage, for at most 75 s, when
[they are kept there](#the-mirrors-in-object-storage): that writes only its own disk. Until then its `/healthz` says
`warming` with a 503 if another machine holds, so Fly keeps the old one, which goes on acting. Once the new one is healthy
Fly still takes 20 s to stop the old one (10 s before it stops sending it requests, 10 s more before `SIGTERM`), and what
the new one gets in that time waits in its queue.

- Before this, `/healthz` passed at once, and nobody acted from the old one's end until the mirrors were filled: 35 s in
  the deploy of 2027-01-01 23:31 UTC (`fly logs`: released 23:32:11, holds 23:32:46; the fill took 56 s), and a pull
  request's check waited 52 s in the queue after the one at 22:59.
- A machine that restarts, or one that finds no holder, is healthy at once: no other could take its requests. A new machine
  beside a holder that crashed refuses them for those 75 s at most, and asks GitHub for them again once it holds.

## Settings

Every install-specific name is a setting, with tinkworks' values as the defaults, so the live
install keeps working untouched and a second hoster sets names once and edits no file. Export these
in your shell: `scripts/github-app.sh` and the one-time setup commands below read them.

```bash
export FLY_APP=mek                           # the Fly app (its name is global across Fly)
export MEK_GITHUB_ORGANIZATION=tinkworks     # the GitHub organization
export MEK_GITHUB_REPOSITORY=tinkworks/mek   # this repository, org/name
export MEK_GITHUB_REPOSITORIES=tinkworks/mek # repositories whose pull requests mek acts on
export MEK_URL=https://mek.fly.dev           # the public address
```

The deploy workflow reads the Fly app, the public URL and the repositories from the repository's
Actions variables, falling back to the same defaults; set them once with

```bash
gh variable set FLY_APP --repo "$MEK_GITHUB_REPOSITORY" --body "$FLY_APP"
gh variable set MEK_URL --repo "$MEK_GITHUB_REPOSITORY" --body "$MEK_URL"
gh variable set MEK_GITHUB_REPOSITORIES --repo "$MEK_GITHUB_REPOSITORY" --body "$MEK_GITHUB_REPOSITORIES"
```

`scripts/github-app.sh` takes its names from environment variables (its first argument overrides the
Fly app), and derives the public URL from `FLY_APP`:

| Variable | Default | What |
| --- | --- | --- |
| `FLY_APP` | `mek` | the Fly app |
| `MEK_GITHUB_ORGANIZATION` | `tinkworks` | the GitHub organization |
| `MEK_GITHUB_REPOSITORY` | `tinkworks/mek` | the repository, `org/name` |
| `MEK_GITHUB_APP_NAME` | `mek-$MEK_GITHUB_ORGANIZATION` | the App's display name |

`ci/github-app.html` is a template: the script substitutes these names into a copy in a scratch
directory and opens that, never the template.

## Monthly limits

What each tenant may spend in a month is a record in mek's database, one for its machines and one for its boxes
(owner, 2026-12-26). No variable, file or document holds one: the figures below are made up. Without a limit a tenant
gets no machine, and no box run.

- **See them:** `https://<domain>/limits/`, signed in as an admin, or `GET /api/owners/{owner}/limits`.
- **Set one:** with a person's token of `MEK_API_TOKENS` whose grant is `admin` in the tenant. The next job is held to
  it, with no restart. `"warns": true` makes it a warning: machines start past it with no upper bound, the checks say
  that the limit is reached, and mek logs the amounts ([design.md](design.md#the-monthly-limit)).

  ```bash
  curl -X PUT https://mek.fly.dev/api/owners/acme/limits/machines \
    -H "authorization: Bearer $MEK_TOKEN" -d '{"limit_cents": 4200, "warns": false}'
  ```

- **Who changed one:** `GET /api/owners/{owner}/limits/machines/log`.

Whoever holds a tenant's `admin` token can raise its limit, so that token is for who pays. Without `DATABASE_URL` a limit
is in memory and gone at the next start.

The volumes of warm slots and boxes are booked when mek starts: a tenant that gets its first limit has them booked from
the next start.

Versions before this read the limits from `MEK_MACHINE_BUDGETS` and `MEK_BOX_BUDGETS` at each start and stored them,
so the first start after the change finds them in the database. mek no longer reads either variable. A rollback to such
a version sets the limits those variables hold, and starts no machine without the first one; the next version keeps what
it set, so look at `/limits/` after rolling forward again.

## One-time setup

Run these in order, signed in to `gh` and `fly`, with the [Settings](#settings) variables set. None
of them prints a secret.

For `tinkworks/mek`, all of it was done on 2026-12-13: mek runs at <https://mek.fly.dev>
with its database in the Neon project `mek` (AWS us-east-1), and each merge to main deploys. The
commands stay here for anyone who hosts their own.

1. Create the Fly app. Its name is global, so this fails if someone else has it; pick another `APP`.

   ```bash
   fly apps create "$FLY_APP"
   ```

2. Create the `production` environment, which only main may use.

   ```bash
   printf '{"deployment_branch_policy":{"protected_branches":false,"custom_branch_policies":true}}' | gh api -X PUT "repos/$MEK_GITHUB_REPOSITORY/environments/production" --input - --silent
   ```

   ```bash
   gh api -X POST "repos/$MEK_GITHUB_REPOSITORY/environments/production/deployment-branch-policies" -f name=main --silent
   ```

3. Create a deploy token that can only touch this app, straight into the environment. It lasts a
   year.

   ```bash
   fly tokens create deploy --app "$FLY_APP" --expiry 8760h | gh secret set FLY_API_TOKEN --env production -R "$MEK_GITHUB_REPOSITORY"
   ```

4. Deploy. The next merge to main does it; or re-run the last Deploy run, which had no token:

   ```bash
   gh run rerun -R "$MEK_GITHUB_REPOSITORY" "$(gh run list -R "$MEK_GITHUB_REPOSITORY" -w deploy.yml -L 1 --json databaseId -q '.[0].databaseId')"
   ```

   When it has finished:

   ```bash
   curl -fsS "$MEK_URL/healthz"
   ```

5. Create a Neon project in AWS us-east-1. In its "Connect" dialog turn connection pooling **off**,
   copy the URL, and run this. `pbpaste` reads the macOS clipboard.

   ```bash
   pbpaste | sed -e 's/&channel_binding=require//' -e 's/^/DATABASE_URL_DIRECT=/' | fly secrets import --app "$FLY_APP" --stage
   ```

   Turn connection pooling **on**, copy the URL again, and run this. It restarts the machine with
   both URLs.

   ```bash
   pbpaste | sed -e 's/&channel_binding=require//' -e 's/^/DATABASE_URL=/' | fly secrets import --app "$FLY_APP"
   ```

   Then empty the clipboard:

   ```bash
   pbcopy </dev/null
   ```

   Neon's copied URL ends in `channel_binding=require`, which mek's Postgres client can't do: with
   it, every connection fails. Without it the connection still uses TLS and checks the certificate.

6. Check that it migrated: the log says `migrations applied` and `postgres=true`.

   ```bash
   fly logs --app "$FLY_APP" --no-tail
   ```

7. Let people report a security problem privately:

   ```bash
   gh api -X PUT "repos/$MEK_GITHUB_REPOSITORY/private-vulnerability-reporting" --silent
   ```

On GitHub, also require the `ci` check on main (here with a ruleset), and under Settings, Actions,
General choose "Require approval for all external contributors": CI runs a pull request's own code. If
Actions are limited to chosen ones, allow `superfly/flyctl-actions`, `tinkworks/ci-setup`,
`tinkworks/ci-verdict` and `taiki-e/install-action`. Moving the repository resets this to all actions: set it again.

## The first check

mek can post one check, `mek / Cargo.lock`, on the pull requests of the repositories in
`MEK_GITHUB_REPOSITORIES` that are for the default branch. At deploy that is the repository variable
of the same name (`fly.toml`'s value is tinkworks' default). It does that as a GitHub App, which needs
three secrets. Without them `/github/webhook` is a 404, a warning in the log says so, and everything else works. The same if one of them
is missing or malformed; then the log also has an error, "the GitHub App is off", with the variable's name
and never its value.

It is about the `Cargo.lock` at the repository's root only, and
[lock-rules](https://github.com/tinkworks/lock-rules) judges it. The check lists what changed. It is red when a
crate's checksum changed and its version didn't. A crate that is now compiled in more versions, or comes from
a new source, is a warning: cargo-deny judges those by the repository's own rules. It is also red when the
file can't be judged: over 512 KiB, a line that Cargo wouldn't write in version 3 or 4, a
package that it would refuse (no name, a version that isn't one, or listed twice), added, removed, over
10 seconds of work, or GitHub didn't give mek what it needs.

It is grey, "A git dependency changed, not judged", and names the package when a git dependency is new or
moved to another commit, also to one that was locked before: lock-rules doesn't compare commits yet. A grey check doesn't block a merge.

A check sits on a commit, and one commit can be in several pull requests with different targets. So mek
compares with the default branch only, and a pull request for another branch has no check until it is
retargeted: a comparison with that branch could cover a red check with a green one.

The App has these permissions and one event, `Pull request`:

| Permission | Level | For |
| --- | --- | --- |
| Checks | write | posting the check, and finding the one it already posted |
| Contents | read | `Cargo.lock` at two commits, and where the branch left its target |
| Pull requests | read | the event, and whether the pull request is open and at which commit |

GitHub adds Metadata, read, to every App. mek asks for each token with exactly these, for one repository.
`actions()` in a pipeline asks for the same token as the bisect, Actions write and Contents read, to start a workflow and read its run; where the App may not write to Actions, its job has no answer and says so.

The bisect of a red main (#40) starts by itself when a push's run of `ci.yml` on the default branch ends red. It starts
`ci.yml` at the middle merge since the last green run, for the first job that failed, and goes on at each
`workflow_run` event that ends one of its runs. The answer is a neutral check, `mek: red main`, on the red run's commit.
mek stores nothing of it: the runs' names say what was tested. A repository opts in with four `workflow_dispatch`
inputs (`bisect`, `job`, `ref`, `test`) and the `run-name` of this repository's `ci.yml`; `job` is the job's name as
GitHub shows it, and a choice, so that GitHub refuses one the workflow doesn't have. Without them GitHub refuses the start, and mek's log says so once for each red run. What it can't
tell: a job that fails at an older merge for another reason (a broken download) counts as failed there.

Once the bisect names a merge, or when main was never green, mek opens an issue (#41): the run and its failed job (each of
up to four failed jobs of that name, as the halves of `rust` are), the
merge and its pull request, the bisect's runs and the part of the job's log around the error, masked and with no
mention in it. One issue stays main's until a run passes: each later red run is a comment there, also if the issue was
closed. Nothing is opened when the results disagree, or when main passed meanwhile. The report asks for a token of its
own, with Actions read, Issues write and Pull requests read. Where the installation hasn't accepted Issues write,
GitHub refuses it: mek's log has one warning for each red run, and the check is posted as before. It makes the label
`mek: red main` if the repository lacks it, and lists only the issues with that label its bot opened. mek never closes
the issue.

Watching main's Actions runs (milestone 2, #39) needs more, which the owner added by hand in the App's
settings on 2026-12-15 and accepted on the organization's installation — mek must not ask for them until
they are there, or GitHub refuses every token:

| Permission | Level | For |
| --- | --- | --- |
| Actions | read | the `workflow_run` event, and later reading a run's jobs and logs |

and the event `Workflow run`, subscribed in the App's settings. The code handles `workflow_run`; that a
delivery is recorded for a run on main is still to be seen (redeliver one from the App's Advanced tab).

Judging the merge queue's groups (#160) needs one more, which mek doesn't ask for in its tokens, so it can be
added at any time:

| Permission | Level | For |
| --- | --- | --- |
| Merge queues | read | the `merge_group` event |

and the event `Merge group`, subscribed in the App's settings. A `checks_requested` group on the default
branch gets the checks of the base's pipeline (never one that the group brings) on the group's own commit,
or the check on `Cargo.lock` where the base has no pipeline. Its run is the group's own
(`group/<number>`), not main's: it reuses what needs no machine for the same inputs, as any run does, and takes
machine answers only as below. For the queue to land on `mek`, the branch's ruleset requires `mek`
and the merge queue is turned on.

**A group gets a machine only when mek knows whose pull requests it holds.** mek asks GitHub and its own
runs, never the branch's name (which anyone with push access can give a branch; it is only the pull request to ask
about). A group is one pull request's when its commit is the one commit after the queue's base, GitHub says that
pull request is open and for the default branch, and mek's newest finished run of the pull request's newest commit passed,
on GitHub's merge of exactly that commit, with the tree of the group's commit: the group holds the code the pull
request passed with. The proof is mek's record of the run, not the merge that GitHub shows now, so a pull request
pushed to since is not known. Then the group has the rights that pull request has alone: a fork's gets no machine,
and the check's summary starts with "Pull requests in this group".

A group of one takes the passed answers that the proof run's machines made themselves, those with no named inputs
too. An answer that run took from another run isn't taken again from it: the group looks for it by its inputs as any
run does, and where that finds nothing (a function with no named inputs, or a run whose answer came from main or from an
earlier push of the pull request) a machine starts. So a pull request pushed again with the same files, whose run
reused `format`, `shellLint` and `textLint`, gave a group that started four machines (those three and `shellTest`),
not one. A machine also starts for `shellTest` always (it reads git, so the commit and its history), and `actions()`
runs a workflow again (it names the merge commit). What needs no machine and names the commit or the base (`plan`, `repoRules`, `lockRules`) is computed again, as it
costs nothing. The machine answers a group makes are its own (`group/<number>` in the database), and no other run
reads them, main's included. A group of several, a pull request pushed to or closed since, one that mek or
GitHub can't say anything of, or code other than the pull request passed with (main moved on since its last run)
is not known: no machine, and each machine job in it has no answer, so `mek` is red and the group fails unless every
answer is reused. Naming every member of a group of several is still to be built; who broke one is named (below). Nothing of this runs while the
merge queue is off. A deploy that rolls back leaves `group/<number>` runs in the database, as the migrations' rule
allows for a scope the mek before doesn't know: it reports such a run when it takes runs over and leaves it, and
never writes to it. But its runs page and `Store::recent` fail while one is among the newest runs, until newer runs
push it out (measured by no test: the mek before isn't in this repository).

**A red group of several says what broke it** (#423). The verdict is posted red at once. Then mek judges parts of the group,
the commits the queue made on the way to the group's own, and halves what is in doubt until one commit is left: the job
passed on the part before it and fails with it, twice, the second time with no earlier answer reused. The verdict is
posted again with that at the top, and where GitHub says whose commit it is, that pull request's newest commit gets a grey
check, `mek: merge queue`. Nothing is posted on the parts.

- Nothing is named when the job fails on the queue's base too (main is red by itself), has no answer on a part, doesn't
  fail the second time, or the split takes over 5 minutes. A part gets no machine, as no group of several does, so only a
  job that needs none, or whose answer is reused, can name. A file that mek can't read is no answer, never a failure.
- Each part is judged as if it changed what the whole group does, so that `plan` asks for the same jobs.
- A pull request is named only by GitHub's own data: a merge commit's second parent is the newest commit of one open pull
  request for the default branch, or the commit is the group's own, whose pull request the `merge_group` event names. The
  message isn't asked, as its author can have written it. So where the queue squashes or rebases, a commit in the middle of
  the group is named alone; GitHub's list of the queue's entries would say whose it is, and isn't read yet. In a queue that
  rebases, a commit can also be a part of a pull request that a later commit of it mends.
- If mek stops in the middle, or GitHub keeps failing, the group stays red with nothing named, and a delivery sent again
  doesn't start the split again.

**Other queues** go behind the same interface, `MergeQueue` in `crates/mek-github/src/group/queues.rs`: which delivery
is a candidate of the queue's, what it was made on and whose pull requests it holds, where the answer is posted, and how
a pull request is taken out. Plugins are mek's own code. Besides `merge_group`, a push of a branch other than the default
one, and a pull request that a bot opened from a branch of the repository itself, are offered to each queue. GitHub's is
the only one so far, and it takes neither. Nothing calls for a pull request to be taken out yet (#427).

Recording an organization's first owner (#481) needs one more, which the owner adds in the App's settings. It
can be added at any time, because no other token asks for it: the only request that does asks for a token of
its own, `members: read` and no repository, and never `PERMISSIONS`'. GitHub refuses a token that asks for more
than the installation has accepted, so the check must not share a token. GitHub lets only an organization's
owners install an App that asks for an organization permission (docs.github.com, "Installing a GitHub App from
a third party"), which is what makes the installer an owner here.

| Permission | Level | For |
| --- | --- | --- |
| Members (organization) | read | `GET /orgs/{org}/memberships/{username}`: whether the installer is an active owner |

Until an installation accepts it, only this check has no answer: the token is refused, nobody is recorded and
the log says why; everything else goes on.

"Re-run" on one of mek's checks needs no permission and no event of its own: GitHub sends `check_run` and
`check_suite` to every App that may write to Checks ([design.md](design.md#when-someone-presses-re-run)).
After a rollback to a version from before it, any event on a pull request that was run again posts the first round's
verdict over the later one's, because that version doesn't know rounds. Push a commit to such a pull request.

### Switching it on

mek has to be deployed first (steps 3 and 4 above). No secret is shown, saved in a file or typed.

1. Run this, signed in to `gh` and `fly`. It checks that `fly` can reach the app, because GitHub gives the
   secrets only once, then opens a form and waits:

   ```bash
   scripts/github-app.sh
   ```

2. Press the form's button. GitHub shows the App before it creates it; its name must be unique on GitHub,
   so change it there if it is taken.

3. The browser then goes to an address on `localhost` that doesn't load. That is expected. Copy the whole
   address, paste it where the script waits, and press Enter. It has a code that works once, within an
   hour. The script sends nothing unless the address has one, then trades it for the App's id, key and
   webhook secret and gives them to Fly, which restarts mek. Last it asks mek, and says so if mek didn't take
   them.

4. Install the App: on <https://github.com/organizations/$MEK_GITHUB_ORGANIZATION/settings/apps>, choose it, then
   "Install App", the $MEK_GITHUB_ORGANIZATION organization, and "Only select repositories" with the ones in `MEK_GITHUB_REPOSITORIES`.

5. Open a pull request, or push to one. Its check appears within seconds, and the log says
   `looked at a pull request`:

   ```bash
   fly logs --app "$FLY_APP" --no-tail
   ```

To replace the secrets, delete the App on GitHub and start again at step 1. To switch the check off:

```bash
fly secrets unset --app "$FLY_APP" MEK_GITHUB_APP_ID MEK_GITHUB_APP_KEY MEK_GITHUB_WEBHOOK_SECRET
```

### What can go wrong

- **mek is down or restarts:** GitHub doesn't send a delivery again by itself, and mek keeps the waiting
  ones in memory. On a normal stop it finishes them, for up to 10 seconds. After that, push again, or
  on the App's page, "Advanced", redeliver.
- **A delivery comes twice, late or from someone who recorded it:** nothing changes. mek asks GitHub how
  the pull request is now, and doesn't post a check that is already there. Two meks at the same moment can
  both post one; each looks again afterwards, so the newest check is the right one.
- **GitHub fails:** mek tries four times, and waits for a rate limit that ends within a minute. Then it logs
  the error and posts a red "Not judged", unless the commit already has a check. If GitHub doesn't answer
  that question, or the post fails, no check appears.
- **Someone sends a `Cargo.lock` made to be slow:** it gets a red check, and other pull requests wait until that
  work ends. If that takes over some 45 seconds, they get "Not judged" and need another push.
- **A stranger floods the webhook:** only a whole body shows whether its signature is right, so mek reads
  strangers' too: 128 at once, each for at most 3 seconds and 1 MiB. When another arrives, the one that has
  been unfinished longest gives way, so requests that stall can't keep GitHub out. It takes more than 128
  new requests in the moment in which GitHub's body arrives, again and again. Such a flood can lose
  deliveries, or make the whole server slow; mek has nothing of its own against that.

## The daemon intake

A local `mek daemon` watches a worktree and sends each tracked change to `/daemon/*` (slice 1 of
#44/#45; docs/cli.md, "Before the push"). The routes are off unless `MEK_DAEMON_TOKEN` is set, and ask
for it as `Authorization: Bearer <token>` on every request, compared in constant time before the body
is read. The token is a secret: it never appears in a log, error or response, and the client takes it
from `MEK_DAEMON_TOKEN` only, never a flag.

- **Transport.** The public listener is behind Fly's TLS proxy. The client requires `https://` for any
  server URL whose host isn't loopback (`localhost`, `127.0.0.1`, `[::1]`), and refuses plain `http://`
  elsewhere.
- **Limits** (checked arithmetic, rejected early from `Content-Length` and again on the read): a blob
  is at most 4 MiB; the `missing` request is at most 64 KiB and 1000 hashes; a manifest is at most
  1 MiB and 1000 files, with a path at most 1024 bytes.
- **Rate limit.** The three routes share one token bucket, 10 requests a second with a burst of 20;
  over it they answer 429.
- **Quota and retention.** The store is content-addressed (one blob per SHA-256) and records are
  idempotent by `(repository, manifest hash)`. Per repository, changes are capped at 1000 and the blobs
  they reference at 64 MiB; over either, a new change is refused (422). All stored blobs, referenced or
  not, are capped at 256 MiB together, so uploads no change records can't grow the store. On an
  authenticated write, changes older than 24 hours are pruned with the blobs they leave unreferenced.
  Nothing asks the database on a timer while idle, so these numbers are enforced on the daemon's own
  writes.
- **What a manifest records.** The base commit (the newest one the remote has, else `HEAD`), the branch or detached `ref`, a worktree id
  that is a SHA-256 of the canonical path (never the path itself), `redacted` (a change the user
  reviewed and redacted, sent with `--send-redacted`), each changed tracked path with its action, git
  mode and blob hash, and tracked files left out with a reason. The daemon verifies the base is a
  commit in the repository (`git cat-file -e`); the server validates the manifest's shape.
- **What it starts (#45).** When the App acts on the repository, mek keeps a git mirror of it and the change left no
  file out, the answer says `"checking": true` and the pipeline runs on the files
  ([design.md](design.md#work-that-isnt-pushed)). The commits it makes are in `.unpushed/` under the mirrors' root,
  apart from the mirror, and are deleted when the run ends. A deploy that rolls back leaves `unpushed/<number>` runs in
  the database, with the same cost as `group/<number>`: the mek before can't list the newest runs while one is among
  them, and `POST /daemon/local/*`, which looks a repository up in that list, fails as long.
  The files of a change may have 32 MiB together, each file counted, also when several have the same content; over it
  nothing runs before the push.
- **Scanning and quarantine (#68).** After the token and the limits, before storing, the server scans
  every blob's bytes and the raw manifest JSON (so a secret in a path string or the ref counts too)
  with `erk-scan`. Clean content is stored exactly as above. A finding stores nothing of it: the blob
  or manifest is quarantined **by reference** in `mek_quarantine` (migration 7) as
  `blob sha256:<hash>` or `change sha256:<manifest hash>`, with the repository, the safe report JSON
  v1 and a timestamp: never the bytes, the manifest contents or the secret. The answer is 422 with
  code `quarantined`. A scan that fails stores nothing either and answers 503 `scan_failed`, so a
  client retries instead of reading it as a quarantine.
- **Repository attribution.** A blob upload carries `?repository=OWNER/NAME` (400 without it or when
  it isn't a repository); only a quarantine is attributed to it, since a blob is shared by content.
  A manifest's quarantines use its own repository.
- **Quota and retention for quarantines.** A quarantine counts against the repository's 1000-change
  cap, and pruning on an authenticated write removes quarantines older than 24 hours with the changes
  and blobs. They hold no bytes, so the byte quota is unchanged.
- **Owner alert.** A quarantine logs one warning with the repository, the source reference and the report's
  count and kinds (never a placeholder or an input byte), and a failed scan logs one with its safe
  reason. The alert is rate-limited (a token bucket, 1 a minute with a burst of 5), so a noisy client
  can't flood the log. Fly's logs are the owner's alert channel: `fly logs --app mek`.

## The provenance log

An agent's hooks (`mek hook pre` and `post`) send a signed record of each edit to
`/daemon/provenance/records` (docs/verification/provenance.md, `crates/mek-provenance`). The routes are
off unless both `MEK_DAEMON_TOKEN` and `MEK_PROVENANCE_KEY` are set, and ask for the daemon token and
share its rate limit.

- **What is stored.** One row per record in `mek_provenance_record`: its index, mek's arrival time and
  the signed record (hashes, path, tool call ids and the proof, never file contents). Append-only:
  nothing updates, deletes or prunes a row, so receipts stay checkable. The log is rebuilt from the
  rows on the first provenance request after a start; nothing asks on a timer.
- **Scanning.** erk scans the fields that can hold text (repository, path, tool, tool-use id, and the
  decoded proof) before anything is stored; a finding is quarantined as for the daemon.
- **What counts.** A record proves its tool call only with a proof a configured notary signed
  (`MEK_PROVENANCE_NOTARIES`), once per tool call. None is configured, so every record is unproven and
  no line is labeled an agent's until reseetz's provider proof exists.
- **Labels.** A pipeline that calls `provenance()` gets a neutral check: for each changed file, the
  lines a proven tool call wrote and the lines nobody accounted for. It reads the same log.
- **Receipts.** Each answer carries a receipt: the record's place in a checkpoint the log signed.
  No witness cosigns checkpoints yet, so a receipt shows a later rewrite only to whoever kept an
  earlier checkpoint (docs/verification/provenance.md, "Who witnesses").
- **The key.** Rotating `MEK_PROVENANCE_KEY` starts checkpoints under a new key; receipts signed with
  the old one still verify with the old public key, which `GET /daemon/provenance/checkpoint` showed.

## Answers from the owner's machine

`mek check --pr gh-N` ([cli.md](cli.md#mek-check)) sends each job that passed on the owner's machine to `POST /daemon/local/{owner}/{repo}/pulls/gh-{number}`, as
a reseetz check receipt ([its format](https://github.com/tinkworks/reseetz/blob/main/docs/check-receipt.md)). The route
is off unless `MEK_DAEMON_TOKEN`, `MEK_LOCAL_SIGNERS` and `DATABASE_URL` are set, and asks for the daemon token and
shares its rate limit. Before anything is stored: the receipt's size (1 KiB at most), its strict format and
signature, a key `MEK_LOCAL_SIGNERS` lists (403 otherwise), the same key's signature over the pull request, the
repository in the path being the receipt's, and mek having seen a run of that repository. The receipt names the
repository and the inputs, not the pull request, so the sender signs that too: the header `Mek-Pull-Signature` is an
Ed25519 signature, as 128 hex digits, over `mek-local-pull/1`, a zero byte, the pull request's number as 8 bytes
(highest first) and the SHA-256 of the receipt's bytes (`mek_server::local::pull_message`). Without it, or with another
pull request's, the answer is a 422 and nothing is kept. Receipts and signatures are kept in `mek_run_local`.

`GET /daemon/local/{owner}/{repo}/keys/{key}`, with the same token, rate limit and conditions to be there, is asked first. It
says whether the public key is listed, whether mek has a run of the repository, its `trust` and `packages` settings, and
what this mek's tools come from (`mek_server::local::Terms`).

An answer that a mek before the signature kept answers no new job; its signer can send the same receipt again with the
header. After a rollback to such a mek, it ignores the header and takes receipts as it did, and what it keeps then
doesn't count once mek is deployed forward again.

Removing a key from `MEK_LOCAL_SIGNERS`, or the variable, revokes that key's answers when mek starts with the new list,
once the mek before has stopped: no job takes one any more, a job of an open run that had one runs on a machine, and a
job of an ended run is marked as taken back. That run's outcome stays as it was, and its check on GitHub stays until the
pull request's next event, which runs those jobs again; the log names the runs, to run again by hand. Listing the key again brings nothing back: a new receipt is needed. With a list that
doesn't read, or a value that names no key (an empty one too), nothing is revoked and no local answer counts until it is
corrected or the variable removed.

Only a job of a
repository whose `trust` is `local`, and only a platform-neutral one, takes it. To turn it on for a repository: set
`MEK_LOCAL_SIGNERS` to the keys `mek check` signs with, yours and one per agent (`owner=<hex>,agent-1=<hex>`), then `trust` to `local` for that repository
([settings.md](settings.md)).

## The app's pull requests

With Cloudflare Access and the GitHub App, `/api/app/repositories/{owner}/{repo}/pulls`, `pulls/{number}` and
`pulls/{number}/checks` answer an admin from GitHub, read when asked and stored nowhere (`mek_github::pulls`; the
[README](../README.md#api)'s table). The token only reads (`checks`, `contents` and `pull_requests`), and its calls
come out of the same hourly budget as the checks', so: an answer is kept in memory for 20 s, GitHub is asked again
with its `ETag`, four requests read at once, and with fewer than 1,500 calls left in the hour, or while GitHub asks
to be left alone, only what is kept is answered and the rest is a 503 `github_budget_low` with `Retry-After`.
Commit statuses (the older API) aren't listed: the App has no permission to read them. `pulls/{number}/stack` asks
for them all the same, since GitHub may answer for a public repository, and holds the stack when it doesn't. It makes two
calls for the default branch's rules, one to find each layer, and five to nine on each.

## The app's issues

`/api/app/repositories/{owner}/{repo}/issues` and `issues/{number}` answer an admin from mek's own copy
([mek-issues](../crates/mek-issues/README.md)), in Postgres. Each read first imports what GitHub changed, at most once a
minute for a repository, by a token that may read issues and nothing else, under the same floor of 1,500 calls. While
the installation hasn't accepted the App's "Issues" permission, or GitHub can't be read, they answer what is kept, and
`sync.problem` says why: `issues_refused`, `github_budget_low` or `github_unread`. Issues of a private repository are
kept too, with everything a stranger wrote in them, unmasked.

`/api/repos/{owner}/{repo}/issues` and `issues/{number}` answer the same to a token of `MEK_API_TOKENS`. A person gets what
someone outside wrote, marked `outside`. An agent gets its number, state and author alone until a maintainer accepts
the text ([issues.md](issues.md#whose-words-an-agent-reads)). An agent's token needs `issues:read` for it, which no
token from before has.

`/api/app/repositories/{owner}/{repo}/milestones` and `milestones/{number}` read GitHub as they are asked, as the pull
requests above do, with the same token as the issues; nothing of them is stored. Without the permission they are a 503
`issues_refused`.

## Removed requests and a restored database

A [removed request](requests.md#removing-a-requests-text) is still in the database provider's history for as long as that
goes back. Before restoring to an earlier time, save the ids: `SELECT id, removed_ms, removal FROM mek_request_deleted`.
After it, and before mek serves: in one transaction, `SELECT set_config('mek.delete_requests', 'on', true)`, delete those
ids from `mek_stranger_request` and insert the saved rows into `mek_request_deleted`
with `ON CONFLICT (id) DO NOTHING`, as the restored table may hold some of them; then move the counter of
`mek_stranger_request.id` past the highest of them.

## Logs

The part of a machine job's log that its check shows, and the output of a box run, are in the fetch cache's bucket
(`MEK_CACHE_*`), masked before they get there ([machines.md](machines.md), [boxes.md](boxes.md#over-a-deploy)). Postgres
has what is looked up: the job or run, its outcome, and its log's key (`mek_run_job.log_key`, `mek_box_run.log_key`).

- **Keys**: `logs/<seconds>/job/<job id>/<random>` and `logs/<seconds>/box/<run id>/<random>`, where the seconds are the time
  the log was written. mek reads one only through the row of a job or run that the asker may see; no answer has a key
  or a signed URL, and the URLs a machine gets are of other objects.
- **For 7 days** (`LOG_LIFE`). mek reads no log older than that, whether or not its object is still there: a check then
  says that the log is gone, and a box run is a 404. mek deletes no object and asks nothing on a timer: the
  bucket's lifecycle rule deletes them.
- **A bucket that takes no log** loses none: after 2 s for a job (5 s for the end of a box run) the text goes to Postgres
  instead, with a warning in mek's log.
- **A bucket that gives no log** is asked again for 2 s for a job and 5 s for a box run. Then a check says that the log can't
  be read now, and the log of an ended box run is a 503 until it can be. One log can be lost: that of a box run that goes on
  over a deploy, when the next mek can't read for those 5 s what the one before handed over. The command line says so, and
  the run goes on.
- **Without `MEK_CACHE_*`** every log is in Postgres: a job's for 7 days, dropped when a later job with a log finishes, and
  a box run's for an hour, dropped when the next run or the next mek starts.
- **A log written by a mek before this** is part of its job's summary in Postgres, and stays there.

**Setting it up** (the owner): one rule on the bucket in `MEK_CACHE_BUCKET`, which deletes what starts with `logs/` 7 days
after it was uploaded and touches nothing else. Until it exists the objects stay, unread.

```bash
npx wrangler r2 bucket lifecycle add <MEK_CACHE_BUCKET> mek-logs logs/ --expire-days 7
npx wrangler r2 bucket lifecycle list <MEK_CACHE_BUCKET>
```

## Git mirrors

mek keeps a bare copy of each repository of `MEK_GITHUB_REPOSITORIES` under `MEK_GIT_DIR` (`/data/git`),
fetched on every `push` delivery with the App's installation token (#51; epic #183). The owner chose
bare repositories on a Fly volume, served by `git` itself, and 10 GB as the smallest useful size
(2026-12-18, #184); the volume went when deploys became `bluegreen`. So the image is Debian slim with `git`, not distroless, and its entrypoint
([ci/entrypoint.sh](../ci/entrypoint.sh)) gives `/data` to user 65532 before it runs `mek serve` as that user.

- **The app reads them.** With Cloudflare Access configured, `/api/app/repositories/{owner}/{repo}/refs`,
  `tree`, `file` and `commits` answer an admin from the mirror (the [README](../README.md#api)'s table); until a
  mirror has a branch or a tag they answer 503 `mirror_unready`.
- **No volume.** A machine's own disk starts empty after a deploy, and Fly resets it at a restart. It fills
  from `MEK_GIT_BUCKET` ([below](#the-mirrors-in-object-storage)); without the bucket every start fetches
  everything from GitHub again.
- **Main's run.** The same `push` delivery, when it is for the default branch, also queues a run of the pipeline's jobs that
  write the fetch cache ([design.md](design.md#mains-own-run)). It is in memory like the rest of the queue, so a push lost in a
  restart is made up by the next one; a run left open is continued or ended at start. Nothing asks the database while idle.
- **The App.** It must be subscribed to `push` events (`EVENTS` in `crates/mek-github`); its
  `contents: read` permission is all a fetch needs.
- **Where the time goes.** Each fetch logs `mirrored` with `token_ms` (asking GitHub for the token),
  `init_ms`, `fetch_ms` and `refs_ms` (mek-git's steps) and `total_ms`, so no part of it is unaccounted.

- **Whether they are current.** `GET /mirrors` on the internal port (`fly proxy 9091 --app mek`, then
  `curl localhost:9091/mirrors`), and `GET /api/app/mirrors` for an admin, say of each repository whether its mirror is
  `current`, `behind`, `missing` or `unknown`, with the last push mek was told of, the last fetch and why it failed, and
  the bytes on disk. Current means that a fetch begun after the last push succeeded and brought the commit that the
  default branch's push named. It is kept in memory since the start, where every mirror is fetched, and asks the database nothing.
  `mek_mirrors_behind` counts the repositories whose mirror isn't known to be current (all of them for a moment after a start) and
  `mek_mirror_fetches_failed_total` the tries that failed, retries included.
  `mek repo view -R OWNER/NAME` says the same of one repository to a person with a token of `MEK_API_TOKENS`, but for why a
  fetch failed, which is in the log.
- **Failing.** A fetch that fails after its retries, for want of a token too, is one failure in a row. At 3 the
  repository's mirror is `failing`: mek logs the error `the git mirror is failing`, `mek_mirrors_failing` counts it, and
  the app's list of repositories says so until a fetch succeeds. There is no inbox on mek's server to put it in yet.
- **Runs that did without it.** A run that read from GitHub's API although mek keeps mirrors says why at the top of its
  check and of its page in the app.
- **Room.** After a fetch that leaves the disk at least 80% full, mek logs the warning `the git mirrors' disk is filling up`.
  The disk is the machine's own, so there is no volume to extend: serve fewer repositories, or give the machine more room in `fly.toml`.

### Clone and fetch

With `MEK_API_TOKENS` set, mek serves the mirrors to git (#185), read-only and in protocol v2, git's default since 2.26:

```sh
git clone https://mek.fly.dev/tinkworks/mek.git   # any user name; the password is your token of mek
```

- **Who.** A person whose token has any role in the tenant; not an agent yet. Every clone needs a token, a public
  repository's too: mek doesn't know which ones are public.
- **What.** What the mirror's branches and tags reach, as of its last fetch. An object can be asked for by id while one of them
  reaches it, and not after: the commits of a deleted or force-pushed branch and the merge commits mek fetches for pull
  requests stay in the mirror and in object storage, and are refused as unknown ids are (git alone would serve them in
  protocol v2). Each request is checked for this before git sees it (`crates/mek-git/src/serve/admit.rs`): a clone or a fetch
  of branches costs nothing more, a commit by id a walk of the commits, a file by id, as the checkout of a partial clone asks
  for, a walk of the objects until it is found. Shallow clones, `--filter=blob:none`, `blob:limit=<n>` and `tree:0` work; git refuses other filters. A mirror that
  isn't filled yet is a 503.
- **Limits** (`crates/mek-server/src/git_http.rs`): 3 requests run git at once and the next waits 3 s, then gets a 503;
  a request has at most 4 MiB, zipped or not; an answer has at most 2 GiB and 10 minutes, and ends when either side is silent
  for 30 s; the check has 30 s before that. git makes a pack with one thread and small buffers. A stop cuts off a clone that outlasts the 10 s mek drains for.
- **The log** says `served git` with the repository, the bytes and the milliseconds of each answer, and of its check (`check_ms`).
- **The address.** With Cloudflare Access in front of the whole domain, git can't sign in there: use `https://mek.fly.dev`.

### The mirrors in object storage

With `MEK_GIT_BUCKET` set, each mirror's refs and packs are also kept outside the machine, and the local
repositories are a cache (`crates/mek-git/src/remote.rs`; the owner's choice of R2 and Postgres). A machine
without the volume, or behind, fills its mirrors from there instead of fetching everything from GitHub.

**What is stored.**

- In the bucket, `git/<owner>/<name>/<sha256>.pack`: git packs, each named by its content, cut at about 32 MiB
  (a single object that is larger makes a larger pack). They hold the repositories' files and history.
  Beside them, `git/<owner>/<name>/<sha256>.idx`: the packs' indexes, which git builds from a pack, so that a fill
  needn't.
- In Postgres, `mek_git_manifest`: one row per repository with its generation, every branch and tag, and the
  packs' SHA-256 and length. The row is changed only by compare-and-swap on the generation. Its indexes' SHA-256 and
  length are in the row too; they can be added without a new generation, as they change nothing of what it holds.

**Publishing**, after each fetch: the row is read before the fetch; what its packs don't have is packed and
uploaded; then the row is swapped. A pack is stored before a row names it. During a deploy two machines may
publish: the loser reads the row again, fetches again and publishes. Once 32 small packs have gathered, the
next publish packs the whole repository again. The first publish of a mirror that is already on the volume
happens at the next start.

**mek never deletes an object**, since a machine that read an older row may still be downloading its packs.
So each full repack leaves the packs before it behind, and storage grows by about the repository's size every
32 pushes. Don't expire objects with a lifecycle rule: age doesn't say whether a row still names one. Old `.idx` objects
are left the same way: those of packs a repack replaced, and any that a fill found no use and that was stored anew.

**Filling** a mirror: the machine downloads the row's packs it lacks and their indexes, and checks each one's length
and SHA-256. An index is used if it names its pack's checksum; git builds it instead, one at a time, when the row has
none, when it is missing or wrong or takes over 10 s to get, or when the mirror with it lacks something the refs reach.
An index that was no use is taken out of the row there and then, so that a later publish stores one. A pack whose row has no
index gets one stored at the next publish of a mirror that built it, also when nothing changed. The machine checks
that everything the refs reach is there, then moves the refs. A mirror that wasn't there is
built beside its place and renamed into it, so a half-filled one is never read. A machine does this at start,
before it takes over ([Handover](#handover)), while the one before still serves, 4 repositories at once and the
largest first; after 75 s it takes over
anyway and the rest goes on. A pack that is missing or wrong is logged as a warning, the repository is
fetched from GitHub, and all its packs are published anew.

**Backups.** GitHub has every branch and tag, so the bucket is a copy. Keeping packs from being deleted or
overwritten, with an R2 bucket lock rule, is the owner's option; mek works with one.

**Measuring.** `filled the mirror from object storage` logs `cold`, `packs`, `bytes`, `indexes_reused`, `download_ms`,
`index_ms`, `check_ms` and `total_ms`; `published the mirror to object storage` logs `bytes`, `packs`,
`pack_ms`, `upload_ms`, `swap_ms` and `total_ms`.

**Setting it up** (the owner):

1. Create a bucket for this and nothing else, not the fetch cache's, which may expire objects:
   `npx wrangler r2 bucket create mek-git`.
2. The key needs Object Read and Write on it. Either widen the cache key's token to this bucket too, or make a
   token for it (R2, "Manage API tokens" in Cloudflare's dashboard).
3. Set the name, which restarts mek: `fly secrets set MEK_GIT_BUCKET=mek-git --app mek`. For a token of its own,
   give `MEK_GIT_KEY_ID` and `MEK_GIT_SECRET` on standard input, so they stay out of the shell's history:
   `fly secrets import --app mek`, then the `NAME=value` lines and Ctrl-D. Without `MEK_CACHE_ENDPOINT`, set
   `MEK_GIT_ENDPOINT=https://<account>.r2.cloudflarestorage.com` too.
4. In `fly logs --app mek`, look for `the git mirrors are kept in this bucket too`, then
   `published the mirror to object storage`.

## Deploys

A push to main runs CI; when it passes, `deploy.yml` deploys that commit, waits for Fly's health
check, then asks the public address. Without `FLY_API_TOKEN` it says it deployed nothing and passes.

A deploy takes nothing down (`strategy = "bluegreen"` in fly.toml): Fly starts a second machine with the new
image, waits for its health check, sends it the traffic, and only then stops and destroys the old one
([Handover](#handover)). `scripts/ci/watch-public.sh` asks `/healthz` on the app's `fly.dev` address every
half second while the deploy runs and for 20 s after it, and the run fails if one request fails.

- A migration must leave the running version working, as for a rollback.
- Nothing may live only on a machine's disk or in its memory.
- A deploy that is interrupted can leave two machines with two images, and later deploys then refuse to run.
  `fly machines list --app mek` shows them; find which one serves (`fly logs`) and destroy the other.

A pull request, from a fork or not, can't deploy or read the token: CI has no secret, `deploy.yml`
runs only after a push to this repository's main, and the `production` environment refuses every
other branch. An e2e test keeps the first two true.

To roll back, re-run the Deploy run of the last good commit, which its name gives: it deploys that commit again. The
next merge to main deploys forward. Migrations are not rolled back, so a migration must leave the
previous version working. A commit from before blue/green mounts the volume `mek_git`: keep that volume, or the
rollback has nothing to mount. Such a rollback stops the running machine before it starts the next, so it has
downtime, and the new one may wait up to 3 minutes to take over ([Handover](#handover)). One effect a migration can't hide: the version before the tenants' grotz (#268) doesn't
know the `grotz` setting, so after a rollback to it a tenant with a grotz builds against the shared one
(`GROTZ_APP`, `GROTZ_KEY`), or with no remote cache where those aren't set. Deploying forward again restores its own.
The same for `packages`: a version that doesn't know the setting, or a package it names, lets that repository's jobs see
every package its image has.

### How long a deploy takes

Fly's builder is a `shared-cpu-8x` machine. Such a machine may use 6.25% of its vCPUs' time, half a core here, and more
only from a [balance](https://docs.fly.io/machines/cpu-performance) that grows while it idles. One deploy used
the balance up, and the next ones, each starting as the one before ended, had half a core. Measured on 2027-01-01 (UTC) from
the deploy runs' step times (`gh api repos/tinkworks/mek/actions/runs/<run>/jobs`) and logs (`gh run view <run> --log`):

| Run | Started | "Machine image" | "Deploy" | Web app | The crate `mek` alone, for the machines |
| --- | --- | --- | --- | --- | --- |
| 53162926612 | 16:03 | 102 s | 1,065 s | built | 35 s |
| 53166749569 | 16:34 | 127 s | 569 s | reused | 40 s |
| 53167723609 | 16:46 | 527 s | 721 s | reused | 321 s |
| 53170105370 | 17:07 | 562 s | 1,358 s | built | 328 s |
| 53173051569 | 17:39 | 660 s | 799 s | reused | 324 s |
| 53177547217 | 18:04 | 758 s | 1,578 s | built | 311 s |
| 53182330919 | 18:43 | 679 s | 1,550 s | built | 323 s |

That the balance was empty is read from these times; Fly's own metric for it (`fly_instance_cpu_throttle`) wasn't.
All but about 70 s of "Deploy" was the image: blue/green took 45 s and `watch-public.sh` watches for 20 s more.

So a deploy asks little of that builder:

- **mek is compiled once, on GitHub's runner** (`scripts/ci/build-mek.sh`), where it was compiled twice on the builder,
  once for each image. With nothing cached that
  took 4 min 8 s on `ubuntu-latest` (4 vCPUs) at 916e314, and 2 min 30 s over the target directory of 25 merges before
  (2027-01-01, `time scripts/ci/build-mek.sh`, run 53193148454). It starts from
  [the dependencies that an earlier deploy compiled](#the-dependencies-a-deploy-keeps). The compiler runs in a container that has the source read-only and nothing else of the job, because a
  dependency's build script must not reach the deploy token. When this build fails, the run says so
  in a warning, and the builder compiles mek as before, and once: the two Dockerfiles' `build` stages are the same.
- **The web app is built only when it changed** ([below](#the-web-apps-build)). It is still built on Fly's builder, and is now
  most of what that does.

### The dependencies a deploy keeps

A deploy that had to compile mek's dependencies keeps them for the next ones, as an artifact of its own run called
`mek-deps-<hash>`. The hash is of every crate from outside with its checksum, what the root `Cargo.toml` asks of
them, the profiles, `.cargo/config.toml`, the image's name and fly.toml's build arguments (`scripts/ci/build-mek.sh key`). Of the 40 merges
before 5427deb1 (2027-01-01), 2 changed the crates or what is asked of them.

What is kept is linked into the mek that is deployed: whoever can write it controls the deployed server and all that the
server can read, and nothing in the repository would show it. So:

- **Only a deploy writes it.** Any run can upload an artifact with this name, a fork's pull request too. So `scripts/ci/mek-deps.sh` takes
  one only from a run of `deploy.yml` that `workflow_run` started on this repository's main. GitHub takes the workflow for that event from the
  default branch, and no other run can add to that run's artifacts. Who could still write one can change main or has the
  deploy job already.
- **Not GitHub's cache.** A pull request can't write what main's runs read
  ([GitHub's rules](https://docs.github.com/en/actions/reference/workflows-and-actions/dependency-caching)), but every push to
  main and every run started by hand on main can, under any key. CI's do that with the tests, the tools and the test
  dependencies running in the same job, none of which is in mek, and a run by hand can be at any commit (`ref`), one of a pull request
  included. A `workflow_run` can't save to that cache at all, unless the workflow asks for it. And its 10 GB are full of CI's.
- **The build scripts stay in the container.** They see the source read-only and this directory. The archive is packed and unpacked
  in the container too, so the runner follows no path in it.
- **Other dependencies, another name.** A dependency that is taken out or replaced leaves nothing behind: its build script
  only ever wrote under the old name. While the crates stay the same, what one of them wrote stays too. To
  compile everything again, delete the artifacts:

  ```bash
  gh api --paginate 'repos/{owner}/{repo}/actions/artifacts?per_page=100' \
    --jq '.artifacts[] | select(.name | startswith("mek-deps-")) | .id' | xargs -I{} gh api -X DELETE 'repos/{owner}/{repo}/actions/artifacts/{}'
  ```

- **mek's own crates are not kept.** Cargo tells by the files' times whether those changed. Over a target directory with
  mek's crates in it, newer than the checkout, it compiled nothing, and the mek would have been that of 10 merges before (run 53206776371).

Without a kept one, or when the build over it fails, the deploy compiles everything and keeps that. They expire as the repository's
artifacts do.

Measured on `ubuntu-latest` on 2027-01-01 with the deploy's scripts at 5427deb1, on three runners, each building over the kept
dependencies and then from nothing (run 53208713633, whole steps, with about 7 s for the image's download in the first
of the two):

| Runner | Fetch | Build over them | Build from nothing |
| --- | --- | --- | --- |
| 1 | 4 s | 184 s | 394 s |
| 2 | 3 s | 177 s | 321 s |
| 3 | 2 s | 182 s | 391 s |

On all three the two binaries have the same SHA-256. The archive is 309 MB. Packing it took about 40 s, which
only the deploy that compiled everything spends.

### The web app's build

`ci/Dockerfile`'s `first` and `web` stages build the app (app/README.md, "Build"); deploy.yml skips both
when the live machine has the same `MEK_APP_KEY`. `scripts/ci/web-key.sh` computes that key from what the
stages copy (`COPY . .`: every tracked file) less the files `scripts/ci/web-key.ignore` names, each with its
reason (prose, Bazel's files, lint settings, scripts, the crates only the server uses), and the Dockerfile's text
from its first line to the end of the `app` stage, without the `build` stage. So `rust-toolchain.toml`,
`.cargo/config.toml`, `.dockerignore` and `fly.toml` (its `[build.args]` override the stages' ARGs) are inputs. Of the root
`Cargo.toml` the key has what the app's crates can read: not the profiles, nor a dependency none of them inherits. A new
file, a new server crate included, is an input until the list names it. Of the 35 merges from a54f802 to 5c32708 (2026-12-31 to
2027-01-01) the whole `Cargo.toml` and two unnamed server crates moved the key at 14, and this key moves at 9
(`scripts/ci/web-key.sh` run at each, with the list of today). The script refuses a pattern that covers a family of files in a crate the app
compiles, a `COPY` of a source a pattern covers, and `ADD`, a bind `--mount` or a `COPY --from` of another image
in those stages. If git or the script fails it prints nothing and exits 1, and deploy.yml then builds the web app
and sets no key. Before 2026-12-20 the key was
`git rev-parse HEAD:app` and the Dockerfile's versions: a change to `crates/mek-ux` rebuilt nothing, and the
live app kept the old surfaces.

Where the time goes, measured on 2026-12-20 on a 4-vCPU cloud VM (Intel Xeon 2.2 GHz, 8 GB, shared, so
each time is rough: the same phase varied by 5 to 25% between runs). Each stage's commands run one after the
other as the Dockerfile has them, Cargo's registry and git caches and every target directory empty;
`cargo`, `rune` and `wasm-bindgen` were run through a wrapper that logs each call's start and end, and
`bash -x` with `EPOCHREALTIME` timed the rest of Rune's `scripts/web-build.sh`. Seconds:

| Phase | Before | After |
| --- | --- | --- |
| Fetch the app's and Rune's dependencies | 52 | 55 (+ 18 to check Rune out) |
| `cargo install wasm-bindgen-cli` (a cached layer) | 101 | 116 |
| Build the `rune` CLI (a cached layer) | 65 | 81 |
| `web-build.sh`, WebGPU variant: compile, LTO and link | 241 | 282 |
| `web-build.sh`, WebGL variant: compile, LTO and link | 242 | 93 |
| The variants' `rune split`, then `wasm-bindgen` (two each) | 46 + 4 + 47 + 5 | 54 + 5 + 65 + 7 |
| Brotli sizes of every chunk for the manifest, and the other assets (inside `web-build.sh`) | about 120 | about 143 |
| The `spell` wasm (`cargo`, inside `web-build.sh`) | 6 | 8 |
| `web-build.sh` in all | 712 | 659 |
| `first`: the first frame, light and dark, from a desktop debug build | 500 | 185 |
| `web/finish.py`: Brotli 11 and gzip 9 of 31 MB | 118 | 67 |
| **Cold, all of it** | **1,548** | **1,181** |
| A one-line change in app/ (target directories warm): `web-build.sh` | 258 | 301 |
| the same, `web/finish.py` | 129 | 61 |
| No change at all (a rebuild without the key): `web-build.sh` | 248 | not measured |

Since the app moved to Rune 4152d10 it is built once: `--dual-gpu` and the WebGL variant are gone, as Rune has no WebGL2
renderer any more (its `webgl` feature is empty) and falls back to the CPU canvas by itself. What the table and the notes
below say of two variants is from before that.

What each number says:

- **Rune compiled for the wasm twice because the app had two variants** (`--dual-gpu`: WebGPU in
  `app_bg.wasm`, the fallback in `app-webgl_bg.wasm`), and the loader picked one in the
  browser. The variants differ by the `rune/webgl` feature, which only `rune` and the app compile again. But
  Rune's script gives the fallback thin LTO and the first one fat, a different profile, so Cargo built all 101
  units twice (about 620 CPU seconds each, in `cargo --timings`). `--webgl-lto fat` makes the profiles equal:
  the second build compiles 2 units. Two cold pairs of the two builds, one after the other
  (`cargo build -p mek-app --target wasm32-unknown-unknown --release --lib`, then with
  `--features rune/webgl`, in a fresh target directory), took 335 + 340 s and 359 + 335 s as they were, and
  367 + 114 s and 329 + 111 s with `--webgl-lto fat`; the CPU time of the second build fell from 807 to 111 s.
  The deployed files stay the same size: `main` is 13,652,907 B for WebGPU in both,
  13,664,582 B for the fallback against 13,665,645 B, and the whole `/app` folder, with its compressed
  copies, is 52,572,338 B against 52,575,045 B (-0.005%).
- **`first` built Rune at opt-level 2**, which `app/Cargo.toml` gives a debug window you use. The page's first
  frame is a layout export: with opt-level 0 for the dependencies the build takes 214 s (cold, measured
  alone) where it took 500 s, and both HTML files are byte for byte the same as before.
- **`web/finish.py` compresses on every core** now (the Brotli and gzip bindings release the GIL):
  129 s to 61 s on 4 vCPUs, and `diff -r` shows every file of the folder the same as before.
- **wasm-opt is not part of this build, and never was**: the `web` stage installs no binaryen, so
  `web-build.sh` prints "skipping -Oz" (app/README.md, "Tried and not taken": it made `main` larger in Brotli).
- **A one-line change costs about as much as before**: Cargo needs 17 to 22 s per variant, but
  `rune split` (47 to 61 s per variant) and the Brotli sizes written into each split manifest (about 60 s per
  variant, in `publish_split_artifacts_to_stage`) run in full for any change, and both are inside Rune's
  script. A rebuild with no change at all still took 248 s, of which Cargo took 0.5 s: the wasm is the same
  bytes (a comment-only edit gave the same SHA-256), so a cache keyed by the wasm's hash would skip all of it.
  What mek can do without changing Rune is the key above, which skips the stages when nothing the wasm or the
  page reads changed.

Tried and not taken, each on its own, cold, WebGPU variant then the fallback:

| Change | Result |
| --- | --- |
| Thin LTO for both variants | 337 + 140 s against 241 + 242 s as it was (the dependencies are shared, as with `--webgl-lto fat`, but thin takes longer for the first build); `main` 13,653,988 B, +0.008% |
| `codegen-units=16` with fat LTO | 380 + 336 s; `main` 15,630,461 B, +14.5% |
| `codegen-units=16` with thin LTO | 305 + 114 s; `main` 15,625,833 B, +14.4% |
| Both variants' `cargo build` at once, each in its own target directory | 479 s of wall time against 241 + 242: the 4 vCPUs are full; a runner with 8 or more may gain |
| "Fast" release profile (opt-level 1, thin LTO, 16 units) for pull requests and local work | cold 346 + 90 s; a one-line change 10 s in Cargo, 342 s for the whole `web-build.sh`: Rune's own steps dominate. No CI job builds the web app for a pull request, so nothing is switched |
| No LTO, opt-level 1, 16 units, WebGPU variant only | cold 240 s; a one-line change 3.8 s in Cargo; `mek_app.wasm` is 56 MB before the split |

simee's website (`website/scripts/build.sh` at auto-mobile-oss/simee c9192f6, one wasm and no split, fat LTO and
opt-level z; the same VM and method, Rust 1.100.1 where its toolchain file says 1.99.1): cold, `cargo
fetch` 12 s, `cargo install wasm-bindgen-cli` 128 s, the wasm 415 s (Cargo 409), the native exporter
(`cargo build --bin simee-website`, dependencies at opt-level 2) 947 s, the 32 pages 20 s. With a one-line
change and warm targets, the script takes 56 s (Cargo 9 + 16 s). So the 203 s its CI step takes (median,
2026-12-20, from the issue) is neither a cold build nor a warm one. What would help there, with
nothing changed in simee:

- The exporter is the largest phase, as `first` was here. With the dependencies at opt-level 0 (a
  `.cargo/config.toml` with `[profile.dev.package."*"] opt-level = 0`) the script took 414 s, the wasm
  warm, instead of 947 s for the exporter alone cold. Unlike mek's first frame, its pages are not the
  same: all 33 HTML files differ in the second decimal of the SVG coordinates (the logo's `11.47` is
  `11.44`), so that is simee's call, not a free win.
- Thin LTO took 379 s cold against 355 s for fat, and `main` grew by 0.04% (15,443,056 B against 15,437,174 B
  raw): on 4 vCPUs it is no faster, which is also what it did here.
- The script skips wasm-opt when it isn't installed, as it did here; there is no second variant to share
  a profile with, and no `rune split` or Brotli step in it.
- Not measured: the 444 s `cargo test` and 168 s `clippy`. `website/Cargo.toml` has no
  `[profile.test.package."*"]`, which keeps a headless test run from optimizing Rune's GPU stack here
  (app/Cargo.toml) and may be most of the test step.

## Push to verdict, in parts

`mek_push_to_verdict_seconds` is the whole time, from the push (`pull_request.updated_at`) to the
`mek` verdict's check being posted. `mek_push_to_verdict_part_seconds{part=...}` splits it, on
mek's clock, one observation per verdict mek posted. Both are on port 9091 only, never on a public
route. The labels are the four fixed names below, never a repository, a pull request or a commit.

| `part` | From | To |
| --- | --- | --- |
| `queue` | the delivery accepted and queued | the worker takes the job up |
| `plan` | the worker takes it up | the pull request and its merged files read, the run opened |
| `jobs` | the pipeline's program starts | its jobs answered (reused or computed) |
| `checks` | the jobs answered | the `mek` verdict, with every job in its summary, posted |

The push to the delivery's receipt is `mek_webhook_delivery_seconds`. The time of a failed
try counts in the part it was in, added to the next try's. The wait between two tries is in no part: it is
the span `retry`. A run that another mek already ended has no parts here.

The parts are the spans of the run's trace (`mek_runs::trace`, #190), and the log line `push to
verdict` prints the stages of that tree for each verdict. Whatever time in a span its children don't cover is
`mek_unattributed_seconds{span=...}`: the owner's rule is that every millisecond of a run is
attributed (#189), so anything above the first bucket there is a gap to name. `jobs` still has the wait for
machines and the jobs' own work in it, which have no spans yet. Its labels are mek's own span names. Under the stages are their calls (#191): each request to GitHub's API, by its method and its path without the
names in it, each query of the run stores, with the wait for a pooled connection (`postgres.connection`) apart, tokens
(`github.token`, with `kept` if GitHub wasn't asked), the run's commits brought into the mirror (`git.run_mirror`) and waits. They have numbers as attributes, never a token, a name or a
text. What is about no run (main's Actions runs, the mirrors, the sweep, re-runs, the start) has traces of its own: in the
metrics, and as a tree in the debug log. `mek_jobs_claim_wait_seconds{kind=...}` is how long a background job was due before
a runner claimed it. `mek_parses_total{outcome=...}` counts the parses of `nagz()` and `a11yLint()` and the processes of `repoRules()` and of `plan()`'s scan of the sources, and
`mek_parse_cpu_seconds{outcome=...}` has their processor time: `judged`, `refused`, past a limit (`size`, `work`, `wait`),
`stopped` or `busy` (its turn didn't come). A trace has at most 1,500 calls; the root's `calls_left_out` says how many more there were.
`mek_span_seconds{name=...}` has each span, and the table `mek_run_trace` the trace of each
attempt at a run, main's own runs included; an attempt that a stopping mek left in the middle has none.

Where the time went on 2027-01-01, 23:05 to 23:22 UTC, in the 15 verdicts whose jobs needed no machine (the `push to
verdict` lines of `fly logs --app mek`; medians, the slowest in parentheses):

| Verdicts | whole | `queue` | `plan` | `jobs` | `checks` |
| --- | --- | --- | --- | --- | --- |
| 4 in which `nagz()` ran on mek's own files | 4.6 s (5.0) | 0 | 1.5 s (1.8) | 2.7 s (2.8) | 0.5 s (0.5) |
| 11 others | 2.3 s (3.0) | 0 | 1.6 s (2.3) | 0.1 s (0.5) | 0.4 s (0.5) |

`plan` was then one round trip after the other: the pull request, its target's tip, the merge's parents, the pipeline, the
commit's checks, and the fetch of the merge into the mirror. The three reads about the merge are now asked side by side,
and so are the checks and the fetch (#408). The table starts at the delivery: from the push to it took 2.5 s more on
average (`mek_webhook_delivery_seconds`, 16 verdicts from 23:00), up to 1 s of it from GitHub's push time in whole seconds.

Per-repository numbers are not yet measured: the labels carry no repository, so a per-repository
table needs another way to read them.

| Repository | push to verdict | slowest part |
| --- | --- | --- |
| not yet measured | not yet measured | not yet measured |

### Merge-queue groups

A merge-queue group has no push: its clock starts when the queue made the group's commit
(`merge_group.head_commit.timestamp`). Its verdicts go to `mek_queue_verdict_seconds`,
`mek_queue_run_seconds` and `mek_queue_job_compute_seconds`, never to the pull requests' histograms above, so a
queue that reuses every answer can't make pull requests look faster. Its parts still go to
`mek_push_to_verdict_part_seconds`.

`mek_github_api_calls{kind=pull|group}` is how many requests to GitHub's API the attempt that posted a verdict
made, a new token's included. A retry's earlier attempts aren't in it, so it is a floor. The run's stored timing has the same number as `api_calls`, so a group's cost
can be read back per run.

| Repository | group made to verdict | API calls per group |
| --- | --- | --- |
| not yet measured | not yet measured | not yet measured |

## How often it asks the database

Neon suspends a database that nobody queries, and bills the hours it is awake.

- **As deployed, idle: never**, after the one ping at boot.
- `/readyz` asks once per request. Nothing calls it on a schedule.
- **With the job queue on** (`MEK_JOBS`, which `fly.toml` leaves off), idle: never either, after
  one look at boot.
- **A stranger's request** (`POST /api/repos/*/requests`) asks once, and can wake a suspended compute:
  accepted. Only a well-formed request to a served repository, within the per-client, per-network and
  global rate limits and the client's share of the repository, gets that far ([requests.md](requests.md));
  a malformed body, a limited client or another repository never does. At most 2 a second, so a
  stranger can keep Neon awake by sending one every few minutes, at the cost of the compute hours.
- **A maintainer who reads, deletes or restores requests** asks it each time; nobody else's call to those routes does.
- **An admin's read of issues** asks three times or so, and a few more while it imports. Nothing imports on a timer.

- **An agent** (`/api/repos/*/agents/*`, with a token) asks once per write, per read of the claims and per read of
  events that may have something new. One that asks for events again from where they end is answered from memory, by a
  mek up for more than 10 minutes that has read that end once since its last write. Nothing runs on a timer: claims lapse when read.

Neon suspends after [5 minutes](https://neon.com/docs/introduction/scale-to-zero) without a query, so
a poll every 5 minutes keeps it awake all month, and one every 15 minutes still
[about 40% of it](https://neon.com/guides/why-cron-job-keeps-neon-awake). `LISTEN` doesn't help: when Neon
suspends it closes the connection and [forgets it](https://neon.com/docs/reference/compatibility), and
connecting again wakes it. So the job runner (`crates/mek-jobs`, `Runner`) has three states:

| State | When | What it asks |
| --- | --- | --- |
| idle | no job running or due, nothing scheduled | nothing: no timer, no query, no connection held. It waits for a job added in this process, which wakes it in memory |
| scheduled | a retry, a snooze or a job's `scheduled_at` is ahead | nothing until it is due; then one claim |
| busy | jobs are running | `LISTEN` on `DATABASE_URL_DIRECT` for other processes' jobs; a look every second; rescue, clean and the counts for `mek_jobs_depth` every second. When the last job ends: the `LISTEN` connection closes, and those run once more |

- At boot it rescues, cleans, counts and looks once, for what an earlier mek left.
- A periodic job (`mek jobs work --heartbeat`) sleeps until its next tick: one query a tick. The
  database sets the next tick by its own clock (`now() + every`), so a mek whose clock is ahead of or
  behind it neither pays a second query to find the tick nor stretches the period.
- Shutdown ends within 25 seconds even if the database doesn't answer, inside Fly's 30-second
  `kill_timeout`. On SIGTERM the runner stops fetching and:
  - every store call the runner makes itself is raced with shutdown and dropped where it stands: the
    boot rescue, each claim (`fetch`) and `next_due` of a queue, each periodic tick (win, insert and
    `periodic_due`), `rescue`, `clean` and `counts` in a busy spell and after it, and `LISTEN`. None of
    them has a timer of its own while the process runs;
  - jobs already running get `shutdown_grace`, **20 seconds** by default (`RunnerConfig`), to finish.
    It was 30, equal to `kill_timeout`, so the put-back below could never run before the kill; if you
    raise it, raise `kill_timeout` in `fly.toml` by the same amount;
  - the jobs still running are then cancelled and put back (`snooze` with no delay: `available`, the
    attempt refunded), each queue in parallel;
  - last, once every queue has ended, one statement puts back everything this worker still holds as
    `running` (`Store::release_worker`: `available` now, `attempt - 1`, where `attempted_by` is this
    worker's id, one value per job). That covers a claim cut off while its statement was in flight
    and a put-back that timed out. It also puts back a job whose handler ran but whose
    `complete`/`fail` failed (a dropped connection), so that job runs again, even on its last
    attempt: handlers must be idempotent;
  - the two put-backs share **5 seconds** (`RELEASE_TIMEOUT`, counted from the end of the grace
    period), so the total stays 20 + 5 = 25 seconds: the last step gets at most 5 seconds from its own
    start, and never runs past 5 seconds after the grace period. What isn't put back in time stays `running` until
    `rescue_after` (below), and comes back with that attempt spent: a job on its last attempt is
    discarded by `rescue` without having run.
  - Not bounded, and not needed to be: a job's own `complete`/`fail` is cut off by the grace period
    with the job.
- Bounds on the connections themselves (`crates/mek-db/src/pg.rs`, for every pool): a checkout waits
  at most 10 seconds for a free connection (`POOL_WAIT_TIMEOUT`), opening one takes at most 10
  seconds (`POOL_CREATE_TIMEOUT`, in place of the operating system's two minutes or so), and
  checking a pooled one 5 (`POOL_RECYCLE_TIMEOUT`). `LISTEN` gives up after 10 seconds
  (`LISTEN_CONNECT_TIMEOUT`, `crates/mek-jobs/src/pg.rs`) and is tried again at the next busy spell.
  A query on a connection that is already up and then stalls has no timeout: only the runner's race
  with shutdown cuts it off, so code outside the runner that queries the pool isn't bounded by
  these.
- Why cancelling is safe. Every store method is one statement on one pooled connection, not a
  transaction held across calls. Dropping the call leaves the connection to finish or fail the
  statement on its own, and nothing else is left half-done:
  - `rescue`, `clean`, `counts`, `next_due`, `periodic_due` and `listen` are idempotent or read-only
    (a `rescue` that committed unheard only misses its in-memory `wake`, and the process is ending).
    A cancelled `listen` leaves no listener and no task (its `Listener` aborts the task on drop).
  - `complete`, `fail` and `snooze` all check `state = 'running'`, so a cancelled one that committed
    anyway is not undone or repeated by `release`.
  - **One case keeps a trace.** A claim (`fetch`) cut off after Postgres ran it leaves up to its
    `limit` jobs `running`, attempted by this worker, with nobody to run them. The last step of
    shutdown (above) puts them back with the attempt refunded, so a job on its last attempt, such as
    `max_attempts: 1`, still runs after the restart. Only if that statement can't finish in the 5
    seconds do they come back at the next `rescue` after `rescue_after`, with an attempt spent. A
    periodic tick won and cut off before its insert is spent: that tick's job doesn't run, and the
    next is a period later. A lost tick leaves no row to put back, so that case stays. Both need
    shutdown to arrive in the milliseconds the statement is in flight. (A claim waiting on a dead
    database never ran.)
- `mek_jobs_busy` on `/metrics` is 1 while busy and 0 otherwise.
- `mek jobs ping` posts to `POST /jobs/ping` on the internal address (`--server`, else
  `MEK_INTERNAL_ADDR`; on the machine itself: `fly ssh console --app mek -C "/mek jobs ping hi --server [::]:9091"`).
  The server adds the job in its own process, which wakes its runner. Like the rest of port 9091 it
  asks for no secret: Fly's private network is what keeps strangers out.
- The tests count the store's calls under paused time: none in 10 idle hours, a job added in the
  process starts within a second, a job an hour out is claimed once, at its time, a periodic tick
  costs one query with the runner's clock hours off, a runner two hours behind doesn't make another
  runner run a tick early, shutdown ends within its deadline while `listen`, the boot rescue, a
  claim, a periodic tick or a busy-spell `rescue` never returns (even with the put-back hung too),
  and boot leaves another worker's recent job running (runner tests in
  `crates/mek-jobs/src/runner.rs`, `POST /jobs/ping` in `crates/mek-server/src/api.rs`).

What this costs:

- **Jobs from another process** (`PgStore::insert_in` or `Store::insert` in another mek, `mek jobs
  work` beside the server, SQL) are heard only while this runner is busy. Otherwise they wait for its
  next wake: a job added here, a scheduled job or periodic tick coming due, or a restart. Add jobs
  through the server, or call `Store::wake` on the runner's store after committing `insert_in`.
- **A job left running by a mek that crashed** is rescued at the next boot or busy spell after
  `rescue_after` (an hour), not on a timer. A mek that restarts within the hour leaves it `running`
  until then, and it runs late. Boot doesn't rescue by worker id (`attempted_by`) instead: two meks
  can run at once (a rolling deploy, a second machine), and the table can't say whether another id is
  a crashed process or a live one, so rescuing at boot would run a live job twice. Telling them apart
  needs a heartbeat column, which is a migration and is not built. A possible follow-up that needs
  none: a stable worker id per machine (Fly's `FLY_MACHINE_ID`, not pid plus a random part), which
  would let a restarted mek rescue its own earlier jobs at boot. It is sound only with one runner
  per machine and one at a time, which a rolling deploy on the same machine may not keep. A mek that stops normally puts its
  running jobs back at once.
- **A busy spell can lose its `LISTEN`** if Neon drops the connection; it is opened again at the
  next busy spell. The look every second covers the rest of that spell.

Issue #35's done-when, checked live after this merges (by whoever runs the orchestration, not by
CI): turn on `MEK_JOBS` for the deployed mek, leave it idle for an hour, and read Neon's metrics for
that hour (Monitoring for the `mek` project, or the consumption API):

- the compute is suspended from about 5 minutes into the hour to its end, and doesn't start again;
- no queries and no rows read or written in that time;
- no connection open while it is suspended;
- `mek_jobs_busy` is 0 on `/metrics` (scraping it asks mek, not the database);
- then `mek jobs ping` as above: the log says `jobs.ping` within a second, and `mek_jobs_busy` is
  back to 0 after it.
