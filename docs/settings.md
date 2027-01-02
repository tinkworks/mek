# Settings

Decided by the owner on 2026-12-16: a repository's settings live on mek's server, edited in the app, the
CLI or the API, with an audit log. A setting such as trust in local results has a default on the server
for every repository, values stored for a tenant and for one of its repositories override it, and a CR
overrides those. One model, `crates/mek-settings`, read by every feature that has a setting.

This replaces the decision of 2026-12-13 ([design.md](design.md)), where a file in the repository,
`mek.toml`, overrode the server. mek no longer reads `mek.toml`.

## The layers

| Layer | Where | Wins over |
| --- | --- | --- |
| `server` | mek's own defaults: every setting has one | nothing |
| `tenant` | stored on mek's server for a GitHub owner, for all of its repositories | the server |
| `repository` | stored on mek's server for one repository | the tenant and the server |
| `CR` | `Mek-*` trailers of the CR's commit message | all three |

`Settings::get(key)` returns the value and its source: `Resolved { value, source }`. A feature asks for
the setting and may show where it came from. `Settings::read` builds the layers for one change from the
stored values (`Store::stored`) and the CR's message.

A tenant is a GitHub owner. Owner and repository names are GitHub's, which ignores their case, so mek
keeps them lowercased.

## Scope

Each setting says which layers may set it (`Key::scope`). A stored value outside the scope can't be
written (the API answers 422); a trailer outside it is ignored and reported as a warning
(`Settings::warnings`); the rest is still read. Trust may be set by any layer, a CR either way (decided in
#98). A setting added later may leave the CR or the tenant out.

## Stored values

`mek_settings::store`: a `Store` holds `(tenant, repository, key) → value` and the audit log. `MemStore`
keeps them in memory (a server without a database, and tests); `PgStore` keeps them in Postgres
(migration `000009_settings`: `mek_setting` and `mek_setting_audit`). The same contract suite
(`store::conformance`) runs on both, on Postgres in CI (`settings_on_test_backend`).

- A write (`store::Write`) is checked when it is made: a known key, one of its choices, a layer in the
  key's scope, and an actor. Unsetting is always allowed, so a value another version of mek left can be
  cleared.
- A new value of a key whose values are unique across tenants (`Key::unique_across_tenants`: `grotz`) has to be claimed for the tenant first ([below](#whose-a-grotz-name-is)): else `StoreError::Taken` when another tenant has it, `StoreError::NotClaimed` otherwise. Postgres takes a lock and the primary key of `mek_setting_owner` is the last word.
- A store changes the value and appends the log entry in one transaction: both or neither. Postgres
  takes an advisory lock per tenant, so two writers never log the same old value.
- A write that changes nothing (the same value, or unsetting what isn't set) writes nothing, the log
  included.
- A stored row is checked again when it is read. One this build doesn't read (a key it doesn't know, or a
  value since removed), left by a newer mek before a rollback, is skipped with a warning, never an error.
  So a migration that adds a key needs nothing from the version before it.

### Whose a grotz name is

A tenant's grotz key comes from the app's name alone, so a name is one tenant's at a time, and asking for it proves
nothing (decided in [#489](https://github.com/tinkworks/mek/issues/489)):

- A name is a tenant's once mek makes the app on Fly and then claims the name (`Store::claim`, called by
  `mek_github::grotz::claims::Claims::create`). Fly gives a name once, so of two tenants that ask, one gets it. When the
  claim can't be stored after the app was made, the app has no tenant until the operator assigns it: mek removes nothing.
- The operator may assign an app instead, where the server runs: `mek grotz assign --tenant OWNER --app APP` claims the
  name and stores the setting, in the audit log as `operator`. `--shared` takes the name from `GROTZ_APP`; whoever may read that tenant's settings then sees the name.
- No tenant gets the name of the shared app, `GROTZ_APP`, any other way. That name is a secret, so the refusal is the
  one of any name that isn't the tenant's. A tenant it was assigned to keeps using that app's own key, `GROTZ_KEY`, not
  a derived one, and the repositories of tenants with no grotz go on using the app too, until `GROTZ_APP` is unset.
- The claim ends when the app is destroyed, and not before Fly confirms it (`Claims::release`): the organization's list
  of apps, whole, doesn't have the app, and it has no volume left. Anything less certain keeps the claim. The release
  also unsets the tenant's setting if it still has the name. Until then the name stays the tenant's, also unset.
- A release names the claim it read by its time, so one that comes late can't end a claim made since.

`claimed_at_ms` in `mek_setting_owner` (migration `000045_setting_claim`) is when a name was claimed. It is null for a
name a tenant only wrote, before claims: that tenant's jobs go on using it and no other tenant gets it, but once the
tenant changes or unsets it, it needs the operator to have it back. The version before ignores the column.

`mek grotz create` and `destroy`, which are to call `create` and `release`, are
[#270](https://github.com/tinkworks/mek/issues/270). mek has no code that destroys an app or a volume of grotz yet.

### The audit log

Every write that changes a value is an entry: an increasing id, the time (milliseconds, from
`mek_core::clock::Clock`), the actor, the tenant or repository, the key, the value before and after
(`null`: unset). mek never updates or deletes an entry. A tenant's log includes its repositories'; a
repository's has its own only. A read returns at most 100 (`MAX_LOG`), newest first.

The actor is the principal of the token the write came with, never something the request says:
`user:alice`, or `agent:waaagh for user:alice` for an agent acting under a person's grant.
One thing the request may say, and only to lower what the token may do: `mek` sends `x-mek-acting-as:
agent` when an agent, or a program without a terminal, asks with its person's token. The write is then
`agent:mek for user:alice`, and may change settings only if the person may (`maintain` or `admin`); it
never raises anything.

## Who may change them

Access is checked by Cedar once mek has it (decided 2026-12-15, [platform.md](platform.md)): fixed roles
for people, scoped grants for agents. Until then `mek_server::settings::allows` holds the same rule:

| Principal | Grant | Read | Change |
| --- | --- | --- | --- |
| a person | `read`, `triage` or `write` | yes | no |
| a person | `maintain` or `admin` | yes | yes |
| an agent, for a person | `settings:read` | yes | no |
| an agent, for a person | `settings:write` | yes | yes |
| an agent, for a person | `checks:read` | no | no |
| an agent, for a person | `agents:read` or `agents:write` | no | no |
| an agent, for a person | `issues:read` | no | no |

`checks:read` is a separate grant, read-only and off unless named: it reads a commit's checks
([github-api.md](github-api.md#who-may-read)) and settings nothing. Written beside a settings grant with
`+` (`settings:read+checks:read`), each keeps its own meaning; neither implies the other, and a token
made without it never has it. `agents:read` and `agents:write` are as separate: they read, or also post, claims,
verdicts and reviews ([mek-agents](../crates/mek-agents/README.md)). So is `issues:read`: it reads a repository's issues,
without the words of one from outside that no maintainer accepted ([issues.md](issues.md#whose-words-an-agent-reads)).

A grant covers one tenant and its repositories, never another tenant. The principals and their grants
come from the Fly secret `MEK_API_TOKENS` ([hosting.md](hosting.md)): entries separated by commas or
newlines, each `PRINCIPAL TENANT GRANT TOKEN`:

```
user:alice acme maintain <token>
agent:waaagh@alice acme settings:write <token>
agent:scout@alice acme checks:read <token>
```

A principal is a login, not GitHub's id: a token is a secret handed out, not proof of a GitHub account
([platform.md](platform.md)).

A token is at least 32 characters and belongs to one entry. A malformed entry turns the routes off and
the boot log names it by its place, never its text. Without the variable the routes are off and answer
404. With `MEK_ACCOUNTS=open` the routes also take the session `mek auth login` got, with the role its account has
in the tenant ([accounts.md](accounts.md#roles-in-a-tenant)). Cedar is to decide later; the routes stay.

## The API

On the public router, each behind a bearer token from `MEK_API_TOKENS` or `mek auth login`, which is checked before
anything else (401), then the names (400), then the grant (403):

| Route | |
| --- | --- |
| `GET /api/owners/{owner}/settings` | every setting of a tenant: `key`, `value`, `source`, `choices`, `layers`; and `warnings` |
| `GET /api/repos/{owner}/{repo}/settings` | the same for a repository, over its tenant's values |
| `GET .../settings/{key}` | one setting |
| `PUT .../settings/{key}` | `{"value": "local"}`: stores it at this layer. Answers the setting as it now resolves and the log `entry` (`null` if nothing changed) |
| `DELETE .../settings/{key}` | removes the stored value, so the layer below decides |
| `GET .../settings/log` | the audit log, newest first: `?limit=` 1 to 100 |

The values resolve without a CR: what a CR's trailers would change is the CR's own.

## The CLI

`mek settings`, shaped like `gh config` and `gh variable`. `-R OWNER/NAME` names a repository,
`--owner OWNER` a tenant; one of them is required. The token is `MEK_TOKEN`, else what `mek auth login`
kept for that server, never an argument; the
server is `--server` or `MEK_URL`; an agent, or a caller with no terminal, may only name `MEK_URL`'s
server with `--server`, so the token goes nowhere else. `--json` prints the server's answer.

```
mek settings list -R tinkworks/mek
mek settings get trust -R tinkworks/mek
mek settings set trust local --owner tinkworks
mek settings delete trust --owner tinkworks
mek settings log -R tinkworks/mek --limit 10
```

## Trailers

In the last paragraph of the commit message, which is not its first, as git reads trailers:

```
Land the parser

Mek-Trust: local
```

`Mek-Trust: local` or `Mek-Trust: remote` overrides trust, either way (decided in #98); a malformed value
is skipped with a warning.

A name is case-insensitive. Trailers that don't start with `Mek-` (`Co-Authored-By`) are not ours.
Any line of that paragraph that starts with `mek-` and has a colon is read as ours, prose included
(`mek-foo: see the docs`).

## Forks

The message of a change from a fork is its author's, so `Change { fork: true }` drops its trailers with a
warning: a fork sets nothing for itself. The stored values are the base repository's and count for a
fork's change as for any other; a fork can't reach them.

## Limits

| Input | Limit | Over it |
| --- | --- | --- |
| CR description | 64 KiB (`MAX_MESSAGE_BYTES`) | the CR layer is ignored, with a warning |
| `mek-*` lines in the last paragraph | 32 (`MAX_TRAILERS`) | the CR layer is ignored, with a warning |
| a `PUT` body | 1 KiB | 413 |
| a log read | 100 entries (`MAX_LOG`) | a `?limit=` over it is a 400 |
| an owner, a repository | GitHub's: 39 and 100 characters | 400 |

## Errors and warnings

A write through the API is the maintainer's own, so a mistake is refused and says what is allowed: an
unknown key is a 404 naming the known ones; a value that isn't one of the choices, or a layer outside the
key's scope, is a 422 naming the layer, the key and what is allowed. Nothing is written.

The CR is the author's text, so a `mek-*` trailer that is unknown, malformed (a value outside the choices,
none, or a name with spaces) or set twice (the first stands) is skipped with a warning, and so is one
outside its setting's scope. It never fails the read.

## Settings

| Name | Trailer | Choices | Server default | Set by | Meaning |
| --- | --- | --- | --- | --- | --- |
| `boxes` | `Mek-Boxes` | `off`, `maintain`, `write` | `off` | server, tenant, repository | Who may run a command on the repository's box with their own sign-in, by their GitHub role at the run ([boxes.md](boxes.md#who-may)). A CR never sets it. |
| `grotz` | `Mek-Grotz` | free text: an app named `grotz-*` | none | server, tenant | The tenant's grotz, the Bazel remote cache of its jobs: the name of its Fly app, in mek's own organization ([machines.md](machines.md#the-remote-cache)). Never a repository's or a CR's: they don't choose which app a key goes to. A name is lowercase letters, digits and hyphens after `grotz-`, 30 bytes at most, and one tenant's alone, also once unset; a name not claimed for the tenant answers 409 ([whose a name is](#whose-a-grotz-name-is)). Its key isn't a setting: it is derived from the name and `MEK_GROTZ_ROOT` ([hosting.md](hosting.md)). Anyone who may read the tenant's settings sees the name, not a key. |
| `limit` | `Mek-Limit` | `stranger`, `quiet` | `stranger` | server, tenant | How strict the 24-hour rate limit is that a report by someone vetted or above puts on the reported person ([vouching.md](vouching.md#the-limit)): `stranger` is what a stranger has (no vouching, their reports queued), `quiet` also stops every statement they would make. The organization's alone, never a repository's or a CR's. Read when the report is made, stored with it: a later change moves no limit that runs. |
| `nav` | `Mek-Nav` | `solo`, `team`, `admin`, `all` | `solo` | server, tenant | The app's tab list a new member starts on: a preset of `mek_ux::nav`. Each person can change their own from there; theirs is kept in their session (docs/sessions.md). |
| `packages` | `Mek-Packages` | `none`, or names from mek's list separated by commas | `all` (not set) | server, tenant, repository | Which of mek's system packages the repository's jobs, and its box, see ([below](#packages)). Never a CR's, a fork's least of all. |
| `trust` | `Mek-Trust` | `remote`, `local` | `remote` | server, tenant, repository, CR | Whether a result from the owner's own machine counts. |

Choices are listed most restrictive first, except `limit`; the first is the server's default and what a read falls back to. (`limit`'s default is a stranger's limits, the first, which is the less strict choice: the strictness is the owner's to raise, mek#482; our choice.) A free text setting (`grotz`, `packages`) has no choices and is checked by its own rule when written and when read; `grotz`'s default is not set, and `packages`' is `all`, the one default that isn't the most restrictive ([why](#packages)).

The box routes read `boxes` at each run. The people routes read `limit` when a report is made. The app reads `nav` for a person who hasn't chosen their own tab list. The worker reads `trust` for each pull request from the repository itself, without the CR's
trailer yet: with `local`, a neutral machine function takes an answer from the owner's machine (design.md,
"Answers from the owner's machine"). The agent engine and how
a CR lands ([design.md](design.md)) are settings to add the same way: a `Key` variant, its name, trailer,
choices and scope. No key may be named `log`: the routes use that word.

### Packages

mek keeps the list (owner, 2026-12-20, [#164](https://github.com/tinkworks/mek/issues/164)): `ffmpeg`, `mold` and
`nasm`, at the versions in [listed-packages.txt](../ci/machine/listed-packages.txt). Adding one is a mek release, and a
tenant can't bring its own image.

```
mek settings set packages ffmpeg,mold,nasm -R acme/widgets
```

- A repository that never set it, nor its owner, sees every package of the list, as before the setting existed; a read
  shows `all` from `server`, and each job's log says so in one line with the command that names them. This is for now:
  the default becomes `none` once every repository has named its own. `all` can't be written, and deleting the value goes
  back to the owner's value or this default.
- A package added to the list later changes nothing for a repository that named its own.
- A write replaces the whole value, so name every package the repository needs. A name that isn't on the list is
  refused (422) with the list in the message. The value is stored sorted, each name once. A repository's value wins over
  its tenant's: `none` there means none.
- Nothing is installed for a job: the machine's image has every package of the list, and `mek job` lets the job see the
  named ones ([machines.md](machines.md#the-image)). A job that runs a program of another one fails with exit code
  127, and its log names the package and this setting.
  A build that looks for the program first (`command -v nasm`, CMake's `find_program`) finds that script, so it fails
  rather than fall back to building without it.
- It is read when a run starts, from the stored values only, and again when mek resumes an open run after a restart: the
  jobs still without an answer then run with the value as it is. mek doesn't run the same merge again, so push to a
  pull request that failed for want of a package.
- The named packages with their versions are among the inputs of a machine job's answer, so an answer is reused only
  with the same set. Not set and a list of every package let a job see the same programs, so they share answers: naming
  all three costs no new run. A job whose packages changed under an open run answers for that run only.
- On the owner's own runner (`on: "mac"`) the setting installs and hides nothing: a job sees what that host has.

## Not here yet

- The server's defaults are built in (`Settings::builtin_server`); loading them from the server's
  configuration comes with the first feature that needs to change one without a deploy.
- The app's settings page. It uses the same routes.
- Fetching the CR's message from GitHub and whether a change is from a fork (`mek-github`), and passing
  them with the stored values to `Settings::read`.
- Accounts and Cedar: until then `MEK_API_TOKENS` holds the principals and their grants.
