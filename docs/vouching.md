# Vouching and reporting

A person vouches for or reports another person in one project: a repository
([platform.md](platform.md), "Strangers, trust and governance"; issue #76). This page says what is
recorded now and how scoring is meant to work once it comes with tot.

## What is recorded

`mek_settings::vouch`, in memory or in Postgres (`mek_vouch`, migrations `000024_vouches` and
`000028_vouch_hidden`). The owner decided its rules on 2026-12-20 (issues #76 and #476) and on mek#482:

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
- **Bounds on what is stored.** One standing statement per author and person; reasons of at most 2,048
  bytes; and **at most 50 reports by one author in one project**, counting every report they made there,
  queued or not, retracted or not. The limit is on all of an author's reports, not on the queued ones
  alone, so that a refusal at it says nothing of the queue. (A retraction frees no place: the report is
  stored still.) Vouches are not reports; they need a vetted person, who a maintainer promoted.
- **One current statement per author and person in a project,** either kind. A second vouch, or a report while
  the author's vouch stands, is refused with the id of the one that stands. Names are compared without
  case, as GitHub's are.
- **Retracting.** Only the author retracts a statement. It stays, with when it was retracted, and the
  author may then make a new one. Nothing is deleted.
- **Hiding.** A maintainer may hide a report; a report is never deleted. It stays stored, whole,
  with who hid it and when, and the hiding is an entry in the action log (`vouch.hide`, target
  `vouch/OWNER/NAME/ID`) written in the same step. A hidden report is left out of the usual read and
  read with `--hidden`. Only a person hides one, never a vouch, and never a report about oneself; the
  same person-and-maintainer rule shows it again (`vouch.unhide`). That the one hiding is a maintainer
  is decided before the store is asked.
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
  (`settings:write`) may report, not vouch; a `read` token writes nothing.
- A maintainer or an owner reads what was said about someone (`mek vouch list`), hides and shows
  reports (with a token of `triage` or more) and reads who did (`mek vouch hide|unhide|log`), and opens
  the queue (`mek vouch queue`, `GET .../queue`, the app's "Queued reports"). An agent never reads them,
  over MCP or a route: a reason may be a stranger's text, so `vouch list` and `vouch queue` are a
  person's operations and `mek mcp` refuses them. Who hid a report, and whether one is queued, are told to
  maintainers only, not to its author.
- Anyone else gets one answer, a 403 that names nothing, whichever repository, person or statement
  they asked about.


## The version before

A queued report is stored under the kind `queued-report`, which the version before this one doesn't know:
that version skips the row (as it does any kind it doesn't know), so a rollback never shows a queued report
as a normal one, and it can't be retracted there. The row still holds its author's place. There is no
migration for it. The migrations are only `000028_vouch_hidden` (two nullable columns, ignored by the
version before) and `000029_trust_one_owner` (an index only).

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
