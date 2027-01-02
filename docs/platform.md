# The platform: mek, waaagh, grotz, erk, reseetz and tot

What each service is, how they depend on each other, and what the owner has decided. Decided by the owner
on 2026-12-13 in one conversation; everything under **Decided** is settled, the rest is a proposal.

| | Is | Is not |
| --- | --- | --- |
| **mek** | The judge, source repository, code review, social coding place and issue tracker; the answer to how source control works when agents write much of the code. A hosted service with tenants. | An agent. mek never runs an agent of its own. |
| **waaagh** | The operator: an ambient agent orchestrator left alone for long periods to work toward goals, from a laptop, a cloud instance or a managed service, with GitHub or mek. | A place code lives or is judged. |
| **grotz** | Infrastructure: the Bazel remote cache and executor mek uses. Owned by mek's owner. | A product. |
| **erk** | The secrets scrubber, open source so it can be verified. | A guarantee. |
| **reseetz** | The proof proxy: shows that a model really said what a transcript says it said. | A scrubber. |
| **tot** | Decision models ("this or that") in Rust: classify, score, detect. | An LLM or an agent. |

## Decided

### mek

- **No agents, ever.** mek may offer an API agents use, and integrate with services that run agents (Hive,
  GitHub and others). It may run decision models (tot) that classify, score or detect; never a model that
  acts, writes code or converses.
- **CI is opinionated.** No free-form scripting to start, only built-in checks and mek's way of doing CI.
  Rust and Bazel first; other stacks may follow.
- **Bazel on grotz.** mek's checks build with Bazel, and grotz is the first and, for now, only Bazel backend.
  mek speaks only the standard remote-execution protocol (REAPI) to it, so other backends (BuildBuddy,
  NativeLink) can be added later to make a customer's migration easier.
- **Hosted, with tenants.** This replaces "one owner per install, no tenants". The free tier: sign-up with
  GitHub or with an email address and a password (owner, 2026-12-18: [accounts.md](accounts.md)), 3
  repositories by default (the operator can raise it at once for a big user), one CI worker at a time as the pool allows, and no remote cache. The paid tier gets its own grotz. A shared grotz with a cache
  per tenant may come to the free tier if there is income.
- **Pricing is linear** (owner, 2026-12-16): paid plans scale with the concurrency bought, and with every
  other cost mek incurs for the tenant, at one markup over mek's cost. The markup is lower than GitHub's and
  covers mek's operations. Plans differ in how much they get, not in what mek does.
- **The interface** (owner, 2026-12-16): a web app and a desktop app first, both Rune, with the same
  features; native mobile last. The web app is responsive from the start: phone, tablet and small
  desktop windows (owner, 2026-12-17).
- **Directories** (owner, 2026-12-17): organization, then optional nested directories, then
  repository. A directory's settings and rules apply to the repositories under it; each person may
  hide directories and navigate by search instead (PRODUCT.md).
- **Activity** (owner, 2026-12-17): mek adopts the Program Status Protocol (OSC 7501, revision
  0.4) as its model of activity: records at paths, the states `idle`, `working`, `blocked`, `done`
  and `error`, and `blocked` kinds `permission`, `question` and `auth`. `mek` reports OSC 7501 in a
  terminal, and the local daemon brings agents' records from the terminal into the inbox (PRODUCT.md).
- **Notifications** (owner, 2026-12-16): one inbox on mek's server that every device reads. Desktop and
  browser notifications only for items that are important and actionable, never a firehose; email, Slack,
  Discord and Microsoft Teams optional. A user may delegate items to their agent through an integration
  (Hive, for example). tot's models route and group items; fixed rules come first.
- **Review** (owner, 2026-12-16): the reviewer chooses the scope, from part of a change to several
  changes, and may approve any of it. Approving part of a change may land that part, or, if the repository
  says so, only count toward the whole. Deterministic policy, never a model, recognizes high-risk code
  (billing, security, personal data, legal liability, network routing and more) and requires one or more
  people for it. Everything else is decided by tot from evals, pushed as far as it goes before a larger
  model is considered. tot runs in shadow mode until, on unseen changes, it agrees with upheld human
  decisions at least as often as an agent reviewer and misses nothing that later broke main. Policy
  matches paths, dependencies, config files and type markers; the repository names who approves policy
  changes, else the tenant admin's setting decides. A rule can't require more people than can approve
  (a solo developer's own approval is the human one). Approvals drop only on hunks whose content
  changed. A part lands only after the pipeline passes on main plus that part alone. The review
  screen opens on what needs the reviewer, shows agent findings distinct and merged by source, zooms
  by breadcrumb and keyboard, marks test coverage per line, shows presence with follow mode, and folds
  mechanical changes only when mek can reproduce them.
- **CI view** (owner, 2026-12-16): a change opens on its verdict and why; reused jobs show their source
  run and matching inputs; failures lead with the failing lines and whether main fails too; flaky tests
  are named with evidence and never retried to green; a repository opens on main's health, then the
  queue, machines and spend; every job and change shows its cost beside GitHub's; the pipeline's
  structure has its own page rendered from the script.
- **Billing** (owner, 2026-12-16): a base plan plus metered use through Stripe. At a limit new jobs
  queue, never billed past it; billing admins raise it, and agents may only request a raise. The page
  leads with spend, forecast and limit, and shows mek's cost and markup per unit. Repositories and agent
  grants can have their own limits. Free tier: up to 10 public repositories per account, Fly's smallest
  machine, concurrency 1, lowest queue priority, raisable per account by mek's operators.
- **Security** (owner, 2026-12-16): alerts for vulnerable dependencies, secrets and policy drift; only
  leaked secrets and reachable (or unmapped high and critical) vulnerabilities interrupt. Agents may be
  delegated fixes, which go through review and policy. Private vulnerability reports open a private
  advisory whose reporter text never reaches an agent; embargoed fixes run private CI until published.
  A push with a secret is refused, and secrets in logs are scrubbed before they are stored.
- **Change requests** (owner, 2026-12-16): a change is a commit with a stable change ID, and a branch is
  a stack. Stacks land bottom-up, each when ready. Every landing goes through the merge queue. A
  change's page leads with its state and what is left; the author's description is labeled and mek's
  computed facts sit apart from it. Stale changes are surfaced, never closed automatically.
  Built: a stack as pure types (`crates/mek-cli/src/stack.rs`), with no store yet. Proposed there, the
  safest reading: a new commit or another change below makes a new patchset, whose verdict and reviews
  start again; the change above one that lands keeps its patchset; a landed change id can't be pushed
  changed, and a dropped one can be pushed again.
- **Issues** (owner, 2026-12-16): work items for operators and their agents, with outside reports
  untrusted until accepted. An issue closes on landing or on its acceptance checks passing on main,
  set per repository and per issue; by default it is verified if it names checks. Sub-issues,
  blocked-by across repositories, milestones, and a "ready" view. Agent claims lapse without activity.
  A one-time import from GitHub; until then mek reads GitHub's issues, as `gh-12`. mek keeps its own,
  numbered in one sequence with its CRs, in its own store (owner, 2027-01-01; the design is [issues.md](issues.md)); two-way sync is a very low priority.
- **Browsing code** (owner, 2026-12-16): a repository opens on its state, then its code. Navigation is
  precise, from an index built as a reused pipeline job. Coverage, provenance blame, owners, policy and
  open changes overlay the code by default. Search covers the repositories you can read; tot decides
  when to widen to public code and runs a small public search anyway. Discovery views (yours first,
  explore, tot's suggestions) are all built and compared. GitHub repositories are browsed from mek's
  mirror, with GitHub's read permissions.
- **Managing repositories** (owner, 2026-12-16): settings live on mek's server, edited in the app, CLI
  or API with an audit log; `mek.toml` is dropped, replacing the repository layer decided on 2026-12-13
  ([settings.md](settings.md)). `Mek-*` trailers keep working as they do. Access is fixed roles for
  people and scoped grants for agents, checked by Cedar. A repository starts with the App's install and
  an immediate run on main. Removal archives for 30 days with an export, then purges. Reviewers can split scope, review in pairs and hand a review on.
- **Code moves to mek** (owner, 2026-12-18): start storing code in mek and work toward GitHub being its
  mirror, one repository at a time ([#183](https://github.com/tinkworks/mek/issues/183)). When mek becomes
  primary for each repository's issues, and for change requests, is still the owner's call, asked again as features land.
- **License: FSL-1.1-ALv2** (Functional Source License, becoming Apache-2.0 after two years), the same
  for every tinkworks repository (owner, 2026-12-14).

### Provenance

- Every change says which credential pushed it: a person, or an agent under a grant. A line is an agent's
  only when mek can prove it: signed edit records sent as they happen, reseetz's proof that the model
  produced each edit, and a replay that matches the push. Any other line is unaccounted, never assumed
  human. A hook's word alone counts for nothing (owner, 2026-12-16;
  [design.md](design.md#which-lines-an-agent-wrote)).
- A change carries its inference source, the conversation that made it, gathered by plugin hooks. Only
  maintainers, collaborators and reviewers may read it.
- Where the source is multiplayer (a Slack code channel, delta.dev), review happens there, and mek links to
  it.
- Agent communication is shown clearly and differently everywhere, never as text a human is expected to read
  or have feelings about as if a person wrote it.
- **Verifiable:** the client signs the context with the user's key when it captures it, and reseetz proves
  that a model's responses came from the provider (zkTLS / TLS-notary style), with no help from the
  provider.
- **reseetz is in the path:** waaagh, and mek's CLI and MCP server, send agentic operations through it;
  mek's server checks that reseetz was in the pipe and used properly.

### Secrets

- **Redaction from the start.** erk scrubs everything before it leaves the user's machine, in waaagh and in
  mek's clients; mek's server scans everything it receives.
- **Disclaimer.** The terms of service say mek is not responsible for redaction: it is a best effort to
  detect, prevent and alert when the service receives a secret of any kind.
- **On a hit:** the client holds the upload and shows what it found. The server quarantines the content and
  alerts the owner. The quarantine keeps a reference to where the secret came from, never the secret.
- **erk** is its own open-source repository, built with everything rust-build has, tear for bug hunting and
  fuzzing, and TLA+ and Lean for formal verification. Techniques: patterns and provider key formats,
  entropy, context, tot classifiers, and matching against the user's own known secrets by keyed hashes,
  so erk never holds them in clear.

### Strangers, trust and governance

- **Trust ladder:** stranger (requests), vetted (issues), contributor (change requests), collaborator
  (review), maintainer (merge, moderate), owner. Each step up is a human decision by someone above.
  Built as data (`crates/mek-settings` `trust`, issue #75): a level per person per tenant, each change an
  entry in the action log that undo reverses exactly. Decided by the owner on 2026-12-20 (issues #75
  and #476, and on mek#482):
  1. A level is changed only by a maintainer or the owner who is above both the old and the new level,
     and never one's own, by any path: a route, a command, an agent acting for them, two requests at
     once, or undoing an earlier change. Changes in a tenant are serialized, so each is judged on the
     levels at its turn. The one exception (mek#482): any person sets the level of their own agent, up
     to their own level, logged like every change. Not an agent for itself or for another agent of the
     same person, not with a `read` token, not somebody else's agent, and it changes no person's level.
  2. Trust can be lowered any number of steps at once. A promotion is one step.
  3. Whoever installs the App is the first owner.
  4. A tenant has exactly one owner (owner, mek#482, 2026-12-20; this replaces the first reading of
     the decision, that an owner may make someone else an owner). The org's owner is the owner of its
     repositories: levels are kept per tenant, none per repository, so there is nothing to override.
     All other roles and permissions are for the other tiers. No change of level, by a route, a command,
     an app action, an agent or an undo, sets anyone to owner or touches the owner's level,
     and so the one exception to rule 1, a person's own agent, never reaches the owner's level: the
     owner's agent stops at maintainer.
     Ownership moves by a transfer of the org to another owner, [below](#transferring-an-orgs-ownership).
  5. Each agent has its own level, never above its person's. It is kept under `agent@person` and
     changed by the rules above. When a person is lowered, the stored level of each of their agents goes
     down to the person's new level in the same transaction (an entry of its own in the action log each)
     and stays there until someone raises it: raising the person again, by a change or an undo, raises
     no agent. A level is also read as the lower of the two, so nothing depends on the write alone. The
     owner's agent stops at maintainer, since there is one owner.

  **The first owner, as built (mek#481).** The `installation` delivery with the action `created`, once its
  signature is checked, calls `found` with the account the App was installed on and the delivery's `sender`
  (`crates/mek-github/src/founding.rs`). A tenant is its account's login and a person is a login, both
  lowercased, and the first owner's row also holds GitHub's numeric ids of both accounts (mek#509, below).
  The ids also check the delivery against itself. Deliveries repeat and come late: a tenant that has any level keeps its
  owner, also when the App is removed and installed again by someone else, and the repeat answers the same
  as any ignored delivery. Nobody is recorded, and the log says why without a name, when the action is not
  `created`, the sender is not a `User` (a bot or an App), the account is neither a user nor an
  organization, a personal account's id is not the sender's, `app_id` is another App's, a field is missing,
  or a login is not one GitHub makes (1 to 39 letters, digits and hyphens: logins of older
  accounts with `--` or a last `-` are recorded; managed users' `_` logins are not recorded yet). A
  field of the wrong type is a malformed delivery. When an owner approves a member's request, the `sender` is
  the owner and the `requester` is not recorded.

  **GitHub's ids beside the logins (owner decision of 2026-12-21 on mek#509: store the id, refuse on
  mismatch).** GitHub lets an account rename its login, and lets another account take a login that was
  given up; an id stays with its account. `found` stores the installation's `account.id` and the `sender.id`
  on the first owner's row (migration 32 adds two nullable columns; a delivery without both ids records
  nobody). A read that names the two accounts, as a delivery can, gets a level only from a row bound to them:
  - Another account under a stored login, a person's or the tenant's (a reused login): refused. An
    installation on an org whose login another account founded records nobody, answers as any ignored
    delivery, and logs a warning with the delivery's id and no names; the action log gets nothing, since
    nothing changed.
  - The same account under a new login (a rename): a stranger there. Nothing moves to the new login, since
    the login is also the key of the action log, the settings and `MEK_API_TOKENS`; the old login's row keeps
    its id, so whoever takes the old login gets nothing from it. A renamed org's installer founds its new
    login as any new tenant.
  - A level with no id stored: rows from before migration 32, from the version before after a rollback, and
    a level granted where GitHub can't be asked (below): refused when above stranger, and never bound to the
    first delivery that comes with the login, which could be the login's next holder.

  A delivery can't read a level by login: the receiver is given `trust::AccountStore`, whose two calls
  (`found` and `level_of_account`) take accounts with their ids, and not `trust::Store`, which also reads by login
  (mek#540). Founding is the only thing a delivery does with the ladder today. These reads stay by login:
  - The level of a token's holder, in the people, transfer and vouch routes and in the stores' own steps: a token
    names a login and no account (below).
  - The level of the person a request names (the subject of a change, a transfer, a vouch or a report), and the list
    of everyone: the ladder is keyed by login. Raising that person, or making them the owner, checks the id
    where GitHub can be asked.
  - An agent's level, `agent@person`, which is no GitHub account.

  The people routes take no signed-in session. A session's role in a tenant is the mek account's, by its own id
  ([accounts.md](accounts.md)), and acting on GitHub as yourself uses GitHub's own rights: neither reads the ladder.

  **A grant binds the grantee (mek#540).** When a route raises a person's level, or a transfer is accepted, mek
  asks GitHub who has the login (`GET /orgs/{org}/installation` or `/users/{username}/installation` for the
  tenant, then `GET /users/{username}` with a token that may read metadata alone), and the id is stored in the
  transaction that changes the level.
  - A login no person has is refused (422). When GitHub doesn't answer, nothing is granted (503).
  - A tenant whose login is another account's now is refused (409), and so is raising a level whose stored id
    is another account's: lower it to stranger first, then grant it again, so the login's new holder starts
    from nothing.
  - Lowering a level asks nothing, so it works while GitHub doesn't. An undo asks nothing either: it restores
    the level of the account that is stored. An agent's level has no account.
  - Without a GitHub App, or with one not installed on the tenant, the level is granted to the login alone, as
    before, and has no id.

  **The ids of owners from before migration 32** come from an operator's command, never from a delivery:
  `mek trust-ids backfill`, run where the server runs (it needs `DATABASE_URL` and the App's variables).
  `--dry-run` asks GitHub the same and writes nothing. For each tenant whose owner has no id it takes the
  tenant's from `GET /app/installations` and the owner's from `GET /users/{username}`, and writes both only if the owner is an
  active `admin` of the organization, or is the personal account itself. What it can't confirm, and each level
  granted to a login alone, stays without an id and is listed with the reason; the latter is bound by lowering it a
  step and granting it again. It changes no level, adds nothing to the action log, and can be run again. It exits with
  an error when GitHub or the database failed for a row. On Fly:
  `fly ssh console --app mek -C "/mek trust-ids backfill --dry-run"`, then the same without `--dry-run`.

  **`MEK_API_TOKENS` names a login, on purpose, and no id.** A token is a secret an operator handed to someone: it
  proves that the holder has the token, and nothing about a GitHub account. An id beside it would be one the
  operator typed, checked against nothing when the token is used. So the routes read the holder's level by login
  (`trust::Store::level`), whoever has that login on GitHub now. A reused login gives its new holder no token;
  to end someone's access, remove their token.

  **An organization's first owner is who GitHub confirms (owner decision of 2026-12-20: only organization
  owners).** The `sender` of an installation on an organization is only who clicked, and by GitHub's
  documentation a repository admin who is not an owner can install an App that asks for no organization
  permission. So mek asks for "Members: read", which only an owner can accept, and, before `found`, asks
  `GET /orgs/{org}/memberships/{username}` for the sender: the role `admin` and the state `active` make the
  owner, with the logins compared without regard to letter case. Another role, `pending`, a 404 (not a
  member), a 403, a token GitHub refuses because the installation has not accepted the permission, an answer
  that can't be read or is about someone else: nobody is recorded, and the log says why with the delivery's id
  and that mek#510's operator command is how an owner is founded by hand (not built yet). That is a final
  answer: GitHub is not asked to deliver again. The request has a token of its own with `members: read` and no
  repository (so an installation on all repositories, or on none, works), never `PERMISSIONS`'. A personal
  account is as before: the sender is the account, and GitHub is not asked. Only `created` makes an owner, so
  `new_permissions_accepted` and `installation_repositories` record nobody; organizations installed earlier get
  their owner through mek#510. A failure of GitHub (5xx, a rate limit, a transport error, a refused App
  token) or of the store answers 503 and logs it, for GitHub to deliver again from the App's "Recent
  deliveries". One limit of 4 seconds (GitHub gives up at 10) covers the token, the question and `found`
  together, also 503: a late commit is harmless, since a delivery again is kept. The line is also written when
  GitHub hangs up first. Unlike the other events, this one is answered after its work, not before.

  **A tenant whose App was installed before this has no owner,** and mek can't learn who installed it:
  GitHub's installation (`GET /app/installations/{id}`) names the account, not the installer, the App's
  token can't read an organization's audit log, and "Recent deliveries" keep three days. Today such a
  tenant can remove the App and install it again, which sends `created` and makes whoever does it the
  owner if GitHub confirms them as an owner of the organization (the installation has accepted "Members: read"), or redeliver a recent `created` from the App's "Recent deliveries". Until then nobody changes a
  level there through the routes. The owner's choices for a way that doesn't need that: mek#510.

  What follows from them, as built: only a person changes a level, never an agent. Nobody is above
  the owner, so no change or undo of a level touches theirs. Two things make an owner: `found`, the first
  one, once per tenant (the store refuses a second, also when two ask at once), and an accepted
  [transfer](#transferring-an-orgs-ownership), which makes the old owner a maintainer in the same step. The
  database has an index that allows one owner per tenant. An undo restores no agent level above its
  person's, as a change would not set one, and agent changes have an undo like any other. The routes and commands
  (`mek trust`, `/api/owners/{owner}/people`) let only a maintainer or an owner change a level, and
  say nothing to anyone else, whether the person or the tenant exists. The token's grant counts too, the
  lower of it and the person's level: changing a level or undoing one needs `maintain` or `admin`, as
  settings do; vouching, reporting, retracting and hiding need `triage` or more; a `read` token writes
  nothing on these routes. Vouching and reporting, queued reports and an agent's report: [vouching.md](vouching.md).
- **A report by someone vetted or above limits the reported person** (owner, 2026-12-20, mek#482, answer 6;
  built: [vouching.md](vouching.md#the-limit)). It goes straight to the maintainers and puts a rate limit on the
  reported person for a fixed 24 hours, which always ends after a day; a maintainer can lift it sooner or take
  a stronger step (a change of level). How strict the limit is, an organization sets (the `limit` setting,
  [settings.md](settings.md)). Anyone else's report only goes into the queue and has no effect by itself, and
  an agent only reports, always into the queue, never with this effect. **Our own choices, not the owner's:**
  the default strictness is the limits a stranger has, the limit never applies to a maintainer or the owner,
  and a person is limited at most 24 hours in any 48 and none within 24 hours after a lift. **What a limited
  person gets, found 2026-12-20 by reading the code:** mek has few limits keyed to a person, so a limit gets
  only these, and invents none.
  - *Stranger's limits that are keyed to a person and so apply* (`stranger`, the default): no vouching
    (`may_vouch` needs vetted), and what they report is queued and has no effect (`counts_as_vouched`),
    whatever their level. Their agents are limited with them. A stricter setting, `quiet`, stops every
    statement they would make (a vouch or a report) with a refusal that says until when; retracting their own
    stays. Nothing else of theirs changes: their level, their token and what a level above stranger allows
    elsewhere stay as they were, since no other part of mek reads a person's level yet (only `Moderate` is used).
  - *Stranger's limits that are not keyed to a person, so a limit can't reach them:* the rate limits and caps
    on `POST /api/repos/*/requests` are per client address, network and repository, for someone with no token
    ([requests.md](requests.md)); the caps of 50 reports a project and 100 a tenant are every author's, not a
    stranger's; `mek_core::ratelimit::Bucket` limits routes by address or by one shared bucket, not by person;
    a fork's pull request gets no machine, decided by where its code comes from (`pull.fork`,
    `mek_machines::decide::Origin`), never by who wrote it; and the monthly limit is mek's own. mek has no rate
    limit for an authenticated person, no per-person cap on machines or runs, and the dispatch decision doesn't
    know a person's level: so a limited person's pull requests, machines and API calls are not slowed. Adding
    one would be a new rule, not a consequence of this one; it is #511.
- **Strangers send requests, not issues.** Requests live in separate lists and storage that agents never
  read, so they can't be prompt injection. Unlike GitHub's all-or-nothing block, this lets strangers ask
  something of a project.
- Once promoted, a user is trusted to that level, and tot models and evals check their issues and inputs,
  more closely the lower their access and as far as it is affordable across all of mek's users.
- **Vouching and reporting** in many ways, scoped to one project by default, feeding a platform-wide trust
  score that grows into human reputation. What is recorded, and the scoring design: [vouching.md](vouching.md).
- **Every action is attributable to a user and as reversible as possible.** Agent actions are recorded as
  "agent X, on behalf of user Y, under grant Z". The exceptions, which are irreversible: project ownership
  transfer, secret purges, legal takedowns. Any other exception needs the owner's direct approval. Each
  exception needs a second confirmation and a waiting period (configurable, with a default), which an admin
  can override to act at once.

#### Transferring an org's ownership

Decided by the owner (mek#492, 2026-12-20): only the current owner starts a transfer; it takes effect when
the new owner accepts; the old owner becomes a maintainer; there is no waiting period. The accept is the
second confirmation that `project.transfer` ([`Exception::OwnershipTransfer`](../crates/mek-settings/src/action.rs))
asks of an irreversible action, so the waiting period of that exception does not apply and a transfer
uses its own verbs, `trust.transfer.*`, written by the trust store alone. Built for the org (the
tenant), in `crates/mek-settings` `trust`.

**One repository apart from its org is not built.** Levels are kept per tenant and none per repository: a
repository's owner is its org's, so a repository can't have another owner until levels can be set per
repository (mek#482, 1). A transfer of one repository to another org is a move of code between tenants,
tracked in its own issue (mek#507).

**State.** A tenant has at most one open transfer, `from` (the owner who started it) and `to` (the person
named, kept under the same key as the ladder keeps people: the login, in lower case). No transfer is the
other state.

| From | Step | By | Result |
| --- | --- | --- | --- |
| none or open | **start** `to` | the owner, a person | open (`from` the owner, `to` the person); any open one is replaced |
| open | **withdraw** | the owner | none |
| open | **accept** | `to`, a person | none, and in one transaction: `from` becomes a maintainer and `to` the owner |
| open | `to` is lowered below maintainer, or removed (stranger) | a change or an undo of a level | none |
| open | `from` is no longer the owner | (only a database edited by hand) | accept refused; the next start replaces it |

- **Who.** Start and withdraw: the owner, read by the store in its own transaction (as `trust::Store::change`
  reads the actor's level), not only by the route. Accept: the named person alone. An agent does none of
  the three, over a route, a command or MCP, whoever it acts for, the owner's own agent included. It
  needs a person's token, at `admin` to start or withdraw and `maintain` or more to accept. The old
  owner's agents stay at most at maintainer, as every agent of an owner does.
- **Who may be named.** Someone mek already knows: `to` must be a maintainer of the tenant now, and still
  is when accepting. So a login that never got a level in the tenant, such as a mistyped one, is a stranger
  and can't be named. That doesn't cover a login that changed hands: the routes read levels by login (a
  token names a login, not GitHub's id, mek#509), so whoever holds a maintainer's login after them, renamed or
  given up and taken again, has that maintainer's level, can be named and, with a token from
  `MEK_API_TOKENS` for that login, can accept, unless the level's stored id is another account's: accepting
  then is refused (mek#540). The owner is therefore shown that key, with the level it holds, when
  starting (`mek transfer start` and the app say it; the answer to `PUT` has it): the person who
  accepts is the token's holder under exactly that key. Not oneself, not an agent's name.
- **What ends it.** Accept; withdraw; a second start (replaces it); the new owner losing the maintainer level
  or being removed (a stranger), which ends it in the same transaction as that change and is its own entry
  in the action log; the old owner no longer being the owner. Accept checks both ends again under the lock,
  and refuses when the action log has any change of `to`'s level after the start, whoever made it and
  with whichever version: an offer can't outlive a lowering, also when `to` is a maintainer again. The owner
  then starts a new one.
- **One transaction.** Accept takes the tenant's advisory lock, as every change of level does, and in
  that transaction lowers the old owner to maintainer first and raises the new owner second, so the partial
  unique index `mek_trust_one_owner` holds at every statement: there is never a moment with two owners, and
  none exists only inside the transaction. Overlapping accepts, an accept against a withdrawal and an
  accept against a change of the new owner's level are serialized by that lock: one wins, the others find
  the transfer gone or the level changed.
- **The action log.** `trust.transfer.start`, `.withdraw`, `.accept` and `.end` (the new owner lowered), each
  on the target `transfer/TENANT` with who did it, and the swap as the two changes of level it is
  (`trust.set` on each person, by the new owner). Neither is undone: the entries of the swap are refused an
  undo as the founding is, since the owner's level is changed by nobody.
- **Rollback.** Migration `000030_trust_transfer` is a table only, which the version before ignores. The
  version before doesn't end a transfer when it lowers the person named, so after a rollback and a roll
  forward that offer is still listed as open. It can't be accepted: accepting needs `from` to be the owner
  and `to` a maintainer at that moment, and no `trust.set` on `to` in the action log since the start. The
  version before writes that log too, so the lowering is in it, also when `to` is a maintainer again.
- **Anyone else.** The routes answer a person who is neither the owner nor the named one with the same 403
  as every other refusal: nothing of the tenant, the transfer or the person.
- Routes `GET|PUT|DELETE /api/owners/{owner}/transfer` and `POST .../transfer/accept`, the commands
  `mek transfer show|start|withdraw|accept` and the app actions `people.transfer`, `.start`, `.withdraw`
  and `.accept` match one to one ([cli.md](cli.md)).

### Operating mek

- **The operator is separate from project owners.** Operator powers (quotas, overrides, abuse, legal) and
  project powers are different permissions in one authorization model that scales to enterprise use: more
  than roles. **Decided 2026-12-15: Cedar embedded.** Cedar is a Rust crate that runs in-process, so a check
  costs microseconds and needs no service or network hop; its policies and entities model the operator/project
  split, the trust ladder and agents acting under grants. Membership and grant data stay in mek's relational
  tables and are hydrated into Cedar's entity store for each check, with a seam to move relationship checks to
  a dedicated ReBAC service later if enterprise scale needs it.
- **The admin surface is part of mek**, and its code is open like the rest; the power is in who holds the
  keys. For now the one operator signs with a private key kept in 1Password; hardware keys later.
- **Operators can see deleted requests from strangers** (owner, 2027-01-01). That they can restore them, and that this is
  the one kind of project content they can read, is mek's reading: [issues.md](issues.md#requests).
- **Operator actions go in a public transparency log**, redacted only for legal matters.
- **Anti-abuse models:** code and training method open, the hosted instance's weights and thresholds private,
  later released after a delay. Off-the-shelf models until tot's own are ready.

#### Operator/owner split prototype

A sketch of the Cedar entities and policies hydrated from mek's tables for one check (illustrative, not
compiled):

```cedar
// Entities: User::"42" (trust: contributor), Project::"acme" (owner: User::"42"),
// Operator::"ops" (scopes: quotas, abuse, legal), Grant::"g1" (Agent::"waaagh-1" on behalf of
// User::"63", action: reviewIssue, project: acme, expires: ...).
permit (principal, action == Action::"readIssue", resource)
when { principal == resource.owner || principal in resource.contributors };

permit (principal, action == Action::"reviewIssue", resource)
when {
  principal == resource.owner
  || principal in resource.contributors
  || (principal is Agent
      && principal.on_behalf_of in resource.contributors
      && principal.has_active_grant(resource))
};

permit (principal is Operator, action in [
  Action::"setQuota", Action::"suspendProject", Action::"legalTakedown"
], resource)
when { principal.scopes.containsAll(action.required_scopes) };

// Operator power never becomes project power: an operator cannot read, review or merge a project's content.
forbid (principal is Operator, action in [
  Action::"readIssue", Action::"reviewIssue", Action::"mergeChange"
], resource);
```

Each check records its principal (user or agent with the grant on whose behalf it acts), action and
resource for the audit trail; operator actions also go to the public transparency log.

### waaagh

- Runs on a laptop or independently, with GitHub or mek. As a mek add-on: shape to be decided once mek's
  agent API exists.
- **State syncs to a waaagh cloud service** unless the user runs locally and opts out, so orchestration can
  move to the cloud or resume when a laptop dies.
- Uses erk to scrub and reseetz to prove what it sends.

### Repositories

Every tinkworks repository is licensed FSL-1.1-ALv2, `Copyright 2026 Jason Pearson`. mek moved in #90;
each other repository has an issue to follow it.

All directions proceed at once; agents organize the work.

## Open, asked as they come up

- The waaagh cloud service: where it runs and what it stores.
- Which off-the-shelf moderation models to start with.
- The markup, and the price of each unit.
- Whether a review carries over when a change is only rebased or reordered in its stack, with the same
  tree (today it doesn't).
  The model in mek-fake keeps approvals for unchanged hunks across a patchset, while `stack.rs` resets
  reviews on any new patchset, so the two differ until this is decided.
