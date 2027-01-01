# Vouching and reporting

A person vouches for or reports another person in one project: a repository
([platform.md](platform.md), "Strangers, trust and governance"; issue #76). This page says what is
recorded now and how scoring is meant to work once it comes with tot.

## What is recorded

`mek_settings::vouch`, in memory or in Postgres (`mek_vouch`, migrations `000024_vouches`,
`000028_vouch_hidden` and `000031_report_limit`). The owner decided its rules on 2026-12-20 (issues #76 and #476) and on mek#482:

- **A statement** is a vouch or a report: who made it, about whom, in which project, when (the
  store's clock) and why, in the author's own words. A report must say why; a vouch may.
- **Who may say what.** To vouch, a person is vetted or above (`may_vouch`; levels are kept per
  tenant, so "in that project" is the tenant's level). Any person who can sign in to the tenant may
  report, a stranger on the ladder included; no route is open to someone with no token. An agent never
  vouches or retracts. It may report someone other than its own person (as `agent@person`, as its level
  is kept), and its report is always queued, whatever its own or its person's level: it never has an
  effect on its own. Nobody vouches for or reports themselves.
- **Vouched and queued.** A report by someone who counts as vouched (`counts_as_vouched`) is handled as
  reports always were: it is among what maintainers read about the person. Every other report goes
  to a **queue** ("vetted to vouch, anyone to report, but vouched reporters carry actual
  consequences whereas others should just go in a queue for tot to decide whether to surface it to repo
  or organization owners/maintainers", mek#482). A queued report is stored whole like any other, marked
  `queued` in every answer a maintainer or the owner reads, left out of the usual read, never counted or
  announced, and not hidden by hand. Nothing surfaces it by itself: that is tot's, in a later issue
  (#494). Its author is told that it was received, and not whether it was queued: the answer is the
  same, and so is the refusal at the limit below. **Open with the owner:** whether "vouched" means the
  ladder level vetted or above, as built, or having a vouch that stands. It is one function
  (`counts_as_vouched`), so the answer is one line. The result is decided when the report is made and
  stored with it, so a later change of level moves no old report.
- **Judged when it is recorded.** The store reads the author's level itself, in the transaction that
  records the statement and under the tenant's trust lock (the one a change of level takes), so someone
  lowered while their request was being read vouches no more and their report is queued. A report is
  hidden the same way: by someone who is a maintainer when it is done.
- **Bounds on what is stored.** One standing statement per author and person; reasons of at most 2,048
  bytes; **at most 50 reports by one author in one project and 100 in all the projects of a tenant**,
  counting every report they made, queued or not, retracted or not. The limits are on all of an author's
  reports, not on the queued ones alone, so that a refusal at one says nothing of the queue; and the same
  refusal answers a report about someone your standing report is already about (a 409 `Standing`, before
  the limits are looked at). (A retraction frees no place: the report is stored still.) A project is a
  name anyone may give, so the routes take only the repositories mek serves (`MEK_GITHUB_REPOSITORIES`),
  and the per-tenant limit bounds a stranger where that list is not set. Vouches are not reports; they
  need a vetted person, who a maintainer promoted, and have limits of their own (#491): **at most 100 vouches
  by one author that stand in one project**, where a retraction makes room, **and 1,000 they ever made in all
  the projects of a tenant**, retracted or not, since a retracted one is stored still. One more, of either
  kind, is a 429 (`too_many`) and isn't recorded. The numbers for vouches are our own choice, not the
  owner's. The version before counts no vouches, so a rollback only lifts that limit.
- **Pages.** What maintainers read about a person and the queue are read a page at a time, newest
  first: a page has at most 100, and `next` (`mek vouch list|queue --cursor`) is where the following one
  starts, absent on the last.
- **One current statement per author and person in a project,** either kind. A second vouch, or a report while
  the author's vouch stands, is refused with the id of the one that stands. Names are compared without
  case, as GitHub's are.
- **Retracting.** Only the author retracts a statement. It stays, with when it was retracted, and the
  author may then make a new one. Nothing is deleted.
- **Hiding.** A maintainer may hide a report; a report is never deleted. It stays stored, whole,
  with who hid it and when, and the hiding is an entry in the action log (`vouch.hide`, target
  `vouch/OWNER/NAME/ID`) written in the same step. A hidden report is left out of the usual read and
  read with `--hidden`. Only a person hides one, never a vouch, and never a report about oneself; the
  same person-and-maintainer rule shows it again (`vouch.unhide`). That the one hiding is a maintainer is
  decided by the store, on the level it reads in the same transaction.
- **What maintainers read:** every statement about a person in their project, standing or retracted,
  newest first, at most 100 a read. Who may read it is decided before the store is asked, as for every
  other permission. The reason is plain text, capped at 2,048 bytes: it is shown to people and never
  given to an agent, since a reporter may be a stranger.

## Who may do what

On mek's server (`MEK_API_TOKENS` names the tenants; the asker's level on the trust ladder and their
token's grant decide, the lower of the two: a `read` token writes nothing here):

- Any person with a token of `triage` or more for the tenant reports (`mek vouch report`), vouches if
  vetted or above (`mek vouch add`), and retracts their own statement. A refusal to retract says only
  that the asker has no such statement, whether it exists or not. An agent with a grant that writes
  (`settings:write`) may report, not vouch; a `read` token writes nothing; an agent with `checks:read`
  alone reads nothing here.
- **An agent with its person's token.** `mek` says that an agent asks when it is one, or a program without
  a terminal (the header `x-mek-acting-as: agent`, with `mek mcp` always), and the server then reads the
  request as `mek@person`'s: an agent's, whoever's token it carries. Its report is stored as `mek@person`
  and queued, whatever the person's level. It changes no level, never vouches, hides or shows nothing, and
  reports only about someone but its own person. It reads what its own level may read (`mek@person` is a
  stranger until someone sets it, and a person sets their own agent's up to their own level), which is, and
  only is:
  - **readable by an agent at maintainer:** `GET /api/owners/{owner}/people`, `.../people/{who}` and
    `.../people/{who}/log` (levels and who changed them), and `GET /api/repos/{owner}/{repo}/statements/{id}/log`
    (who hid or showed a statement). No reasons are in these.
  - **refused (403) at any level:** the report queue (`GET .../queue`), what was said about someone
    (`GET .../people/{who}/statements`), every change of a level (`PUT .../people/{who}`,
    `PUT .../agents/{agent}`, `POST .../actions/{id}/undo`), every step of an ownership transfer (`GET|PUT|DELETE
    .../transfer`, `POST .../transfer/accept`), vouching, retracting, hiding and showing.
  - **allowed:** `POST .../reports`, which is queued. A test pins these lists against the routes `people_routes` registers
    (it reads them from `api.rs`): a new route has to be put in one of them.
  The header can only lower what a token may do. The same goes for settings, which such an agent may
  change if its person may, recorded as `agent:mek for user:NAME`. **The header is sent by `mek` itself:**
  an agent that sends its person's token to the server directly (curl, its own HTTP client) is that person
  to the server, not an agent. Give an agent its own token (`agent:NAME@PERSON`, in `MEK_API_TOKENS`),
  never its person's.
- A maintainer or an owner reads what was said about someone (`mek vouch list`), hides and shows
  reports (with a token of `triage` or more) and reads who did (`mek vouch hide|unhide|log`), and opens
  the queue (`mek vouch queue`, `GET .../queue`, the app's "Queued reports"). An agent never reads them,
  over MCP or a route: a reason may be a stranger's text, so `vouch list` and `vouch queue` are a
  person's operations and `mek mcp` refuses them. Who hid a report, and whether one is queued, are told to
  maintainers only, not to its author.
- Anyone else gets one answer, a 403 that names nothing, whichever repository, person or statement
  they asked about.


## The limit

Decided by the owner on 2026-12-20 (mek#482, answer 6): a report by a person who stands at vetted or above
goes straight to the maintainers and puts a **rate limit on the reported person for a fixed 24 hours**. It
always ends after a day; a maintainer can lift it sooner or take a stronger step (lower their level). How
strict it is can be configured by organization (the `limit` setting, [settings.md](settings.md)). Anyone
else's report only goes into the queue and has no effect by itself. An agent only reports, always into the
queue, never with this effect.

**Our own choices, not the owner's** (a default, the owner may override), marked as such:

- the default strictness is the limits a stranger has;
- the limit never applies to a maintainer or the owner;
- no more than 24 hours in any 48 (the owner fixed the 24), counted in time actually limited, and none within 24
  hours after a lift (the table below);
- the rest of this section: how several reports, a lift, a lowered reporter and a retracted or hidden report
  behave, and where the limit applies (the tenant).

What a limited person gets, in what mek has today, is in [platform.md](platform.md) ("A report by someone
vetted or above limits the reported person"): a stranger's limits that are keyed to a person, and a plain
statement of those that aren't, which a limit can't reach (#511).

**What it is.** A report that counts as vouched (`counts_as_vouched`, read by the store as the report is
recorded) and is about someone who is not then a maintainer or the owner may carry the limit. It is stored with
the report (`limit_kind` of `mek_vouch`, migration `000031_report_limit`: the strictness, who lifted it and when, and when it was first hidden) and which report does carry it is **derived from the reports that stand, whenever the limit is
used** (below). **The end is the carrying report's own time and 24 hours, read against the
store's clock** (`vouch::Store::limit_of`), so nothing runs on a timer and nothing asks
the database while mek is idle. It is the tenant's, not a project's: levels are kept per tenant, so a report in
any repository of the organization limits the person in all of them.

**What the limited person gets** (`stranger`, the default; `quiet` is the stricter setting): they may not
vouch, and the refusal says that they are limited and until when (a 403 `limited`, in the same words
everywhere, never who reported them); what they report is received and queued, whatever their level, so it
limits nobody and counts for nothing until the limit ends. Their agents are limited with them. At `quiet` they
may make no statement at all, vouch or report, until it ends (the same refusal; nothing is stored). Retracting
their own statements stays. Strictness is read from the organization's setting **when the report is made** and
stored with it: changing the setting later moves no limit that runs.

**Who is told.** The limited person reads their own limit (`GET /api/owners/{owner}/people/{who}/limit`,
`mek vouch limit WHO`): limited or not, until when, how strict. **Never who reported them**, nor which
report. A maintainer or the owner reading it also gets the report's id, project and author. Anyone else, an
agent, another tenant's token, asking about anyone, gets the one 403 that says nothing, whether the person
exists or not.

**Several reports.** The rule is one number: **a person is limited at most 24 hours in any 48**, whatever is done
to the reports about them, by any number of people. Each report that may carry a limit (vetted or above when made,
about someone who isn't a maintainer or the owner) asks for the stretch from its own time to 24 hours after it,
cut short where it was retracted, hidden or lifted. The stretches are taken in the order the reports were made,
and each gets only what is left of the 24 hours in the 48 before each moment, counting the time the person was
**actually limited**: a report made while another stretch runs adds nothing (they are limited once, and when
the first stops, the next that stands goes on to **24 hours after the first**, not its own 24); a report made
when 24 hours of the last 48 are used gets none. So a limit is carried by the first report that stands, ends 24
hours after it at the latest, and no sequence of reports, retractions, hides and lowerings makes it longer or
starts a fresh 24 hours sooner than a report that stayed would have. The reported person's side can't switch it
off either: a friend who reports and retracts at once has used a minute of the 24 hours, and the next report
has the rest. Where the decision is made: on the levels the store reads, under the tenant's trust lock (the one
a transfer of ownership takes too), so six reports at once leave one limit; the derivation is
`vouch/derive.rs`, and `vouch::conformance::limit_run` checks the rule over random sequences, in memory and on
Postgres.

What a report does, by what became of the one before it (pinned row by row in `vouch::conformance::limit_table`,
memory and Postgres):

| What happened to the report that carried it | The next report about that person |
| --- | --- |
| it stands, within its 24 hours | is stored, moves nothing; if the first stops, it carries on to 24 hours after the first |
| it ran its 24 hours (also when retracted or hidden after them) | carries nothing until 24 hours after the end; from then, 24 hours |
| a maintainer lifted it | carries nothing until 24 hours after the lift; then what is left of the 24 hours in 48 |
| its author retracted it within the 24 hours | carries what is left of them: a retraction ends the limit then, never makes room for a fresh 24 hours; the same author reporting again has the same, never past 24 hours after the first |
| a maintainer hid it within the 24 hours | as a retraction; shown again, it **doesn't come back**: what was true of a moment stays true |
| its author was lowered below vetted | the limit ends while they are lowered and the next report that stands carries it, to 24 hours after the first; the lowered author's report counts as having run its 24 hours (the trust store doesn't say when they were lowered), so a report after that day is not limited; vetted again, it is a report that stands again |
| it was about someone who is now a maintainer or the owner | nothing: they are never limited |

**Our own choices, not the owner's**, in that table: the 24 hours in 48 (the owner fixed the 24), counting a
lowered author's report as having run, and the cool-down after a lift. A new owner after a transfer, or the old
owner who stays a maintainer, is never limited: the limit is read against the level at that time.

**Servers whose clocks differ.** Each time is stamped by the clock of the server that wrote it and read
against the clock of the server that asks, and nothing corrects for a difference between them (more than one
server runs during a rolling deploy). The 24 hours in 48 holds on one clock. Across two, a limit can start or
end early or late by their difference, and each stretch counted as used can be that much shorter or longer than
the time actually limited. Keeping the clocks together is the host's job.

**Lifting.** A maintainer or the owner (a person, never an agent, never about themselves) lifts the limit that
runs on someone: `DELETE /api/owners/{owner}/people/{who}/limit`, `mek vouch lift WHO`, the app's "Lift a
limit". That the one lifting is a maintainer is decided by the store, in the same transaction, on the level it
reads then. The report stays, whole, stamped with who lifted it and when, and the action log has an entry
(`vouch.lift`, target `vouch/OWNER/NAME/ID` of the report, so `mek vouch log ID` shows it). A lift has no undo of
its own: it only ends what ends within a day, and a stronger step is a change of level. A lift is **final for
every report made before it**: showing a hidden one again or raising a lowered author brings nothing back, and
no report made within 24 hours after the lift carries one. With nothing to lift, the answer is a 409.

**Other endings** (all derived when the limit is read, so a change of the facts moves it at once; the times
of a retraction, a first hide and a lift are stored with the report, so what was true of a moment never changes
later):

- *the report is retracted* by its author, or *hidden* by a maintainer: the limit ends then, or the next
  report that stands carries it (the table above);
- *its author is lowered below vetted* (or is no longer the person they were: any reason `counts_as_vouched`
  says no): the limit ends, or the next report that stands carries it. A report is a vetted person's word,
  and the limit is that word's effect: it is not kept when they lose it;
- *the reported person is promoted to maintainer or the owner*: it ends. They are never limited.

Tests: `vouch::conformance::limits`, `limit_table` and `limit_run` (memory and Postgres, with the fake clock for the 24 hours,
the second reporter, the lift, the lowered reporter, the retracted and hidden report and the maintainer), the routes in
`mek-server`'s `people` tests, `vouch limit` and `vouch lift` in the e2e suite and, on both stores, a report
against a lift and six reports at once (`limits_at_once_on_test_backend`).

## The version before

A queued report is stored under the kind `queued-report`, which the version before this one doesn't know:
that version skips the row (as it does any kind it doesn't know), so a rollback never shows a queued report
as a normal one, and it can't be retracted there. The row still holds its author's place. There is no
migration for it. The migrations are only `000028_vouch_hidden` (two nullable columns, ignored by the
version before) and `000029_trust_one_owner` (an index only: `mek_trust (tenant) WHERE level = 'owner'`,
unique). No row changes and nobody is lowered. On a database that holds two owners in one tenant, which
neither version can have written, 29 fails, and **the runner leaves the database dirty at 29**: `mek
migrate` and `mek serve` (which exits) then say "dirty at version 29" until it is forced. Look first
(`SELECT tenant FROM mek_trust WHERE level = 'owner' GROUP BY tenant HAVING count(*) > 1`); decide which
is the owner and fix the other's row by hand; `mek migrate force 28`; run the migrations again. The
migration's own comment says the same.

`000031_report_limit` adds four nullable columns (`limit_kind`, `lifted_by`, `lifted_at_ms`, `first_hidden_at_ms`) and an index to
`mek_vouch`. The version before reads rows by name and ignores them, so a rollback leaves reports that limit
nobody (a limit running at the time just stops), and a lift is still in the action log. That version hides and
shows a report without stamping `first_hidden_at_ms`, so the Postgres store also reads the first hide from the
action log, and a limit a hide ended stays ended after rolling forward. Its down drops the columns and the
index, not the reports.

## Scoring (design, not built)

Nothing here computes a score, and no formula is decided. The intent: a person's trust in a project
comes from the statements standing about them there, each weighed by its author's own standing in that
project (a maintainer's vouch counts for more than a newcomer's) and by its age, with retracted
statements counting for nothing. A score never promotes anyone on its own: it is evidence a person
above on the ladder reads when deciding a step up, and reports are what a maintainer reviews, not a
penalty applied by arithmetic. A platform-wide score aggregates a person's project scores, weighing each
project by how trusted the project itself is, so a ring of throwaway projects vouching for each other
counts for little; over time that aggregate is the person's reputation. tot's models (tinkworks/tot)
are where the weights, the decay and the defenses against collusion and brigading get designed and
evaluated, before any of it gates anything.
