# Vouching and reporting

A person vouches for or reports another person in one project: a repository
([platform.md](platform.md), "Strangers, trust and governance"; issue #76). This page says what is
recorded now and how scoring is meant to work once it comes with tot.

## What is recorded

`mek_settings::vouch`, in memory or in Postgres (`mek_vouch`, migrations `000024_vouches` and
`000028_vouch_hidden`). The owner decided its rules on 2026-12-20 (issues #76 and #476):

- **A statement** is a vouch or a report: who made it, about whom, in which project, when (the
  store's clock) and why, in the author's own words. A report must say why; a vouch may.
- **People only.** An agent never vouches, reports or retracts, even on a person's behalf, so it can't
  vouch for or report its own person, which is what the owner decided. The owner's words allow an agent
  to speak about someone else; until the owner says so, it doesn't (an open question). Nobody vouches
  for or reports themselves.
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

- Any person with a token of `triage` or more for the tenant vouches or reports (`mek vouch
  add|report`), and retracts their own statement. A refusal to retract says only that the asker has no such statement, whether
  it exists or not.
- A maintainer or an owner reads what was said about someone (`mek vouch list`), hides and shows
  reports (with a token of `triage` or more) and reads who did (`mek vouch hide|unhide|log`). An agent
  never reads them: a reason may be a stranger's text, so `vouch list` is a person's operation and
  `mek mcp` refuses it. Who hid a report is told to maintainers only, not to its author.
- Anyone else gets one answer, a 403 that names nothing, whichever repository, person or statement
  they asked about.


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
