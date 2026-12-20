# Vouching and reporting

A person vouches for or reports another person in one project: a repository
([platform.md](platform.md), "Strangers, trust and governance"; issue #76). This page says what is
recorded now and how scoring is meant to work once it comes with tot.

## What is recorded

`mek_settings::vouch`, in memory or in Postgres (`mek_vouch`, migration `000024_vouches`):

- **A statement** is a vouch or a report: who made it, about whom, in which project, when (the
  store's clock) and why, in the author's own words. A report must say why; a vouch may.
- **People only.** An agent never vouches, reports or retracts, even on a person's behalf: each step
  up the trust ladder is a human decision. Nobody vouches for or reports themselves.
- **One standing statement per author and person in a project.** A second vouch, or a report while
  the author's vouch stands, is refused with the id of the one that stands. Names are compared without
  case, as GitHub's are.
- **Retracting.** Only the author retracts a statement. It stays, with when it was retracted, and the
  author may then make a new one. Nothing is deleted.
- **What maintainers read:** every statement about a person in their project, standing or retracted,
  newest first, at most 100 a read. Who may read it is decided before the store is asked, as for every
  other permission. The reason is plain text, capped at 2,048 bytes: it is shown to people and never
  given to an agent, since a reporter may be a stranger.

No route or command serves this yet.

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
