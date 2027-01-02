# Issues and requests: how mek stores them

The owner's decision (2027-01-01): mek keeps its own issues, in its own store. Syncing with GitHub both ways
stays planned at very low priority; nothing here waits for it or depends on it. GitHub's
items and mek's are numbered apart: GitHub's issues and pull requests are `gh-12` in mek, and mek's own issues and
change requests have normal numbers.

The owner accepted this design on 2027-01-01, and then changed what deleting a request means: it hides it. What is
built is in [Built](#built), and the rest is in the order of [Next](#next). A choice marked "mek's addition" is part of the design but wasn't put to the owner by itself.

## Two stores

| | Issues | Requests |
| --- | --- | --- |
| Written by | people from `vetted` up, and agents under a grant | anyone, with no role |
| Read by | those who may read the repository's issues, and their agents | people with `maintain` or `admin`, deleted ones only as [below](#requests); never an agent |
| Kept | for as long as the repository | for good: deleting one hides it |
| Tables | `mek_issue` (GitHub's), `mek_native_issue` (mek's) and those beside them | `mek_stranger_request` |

No key, view or query joins them. An issue that came from a request doesn't name it: only the request's row
says which issue it became, so nothing an agent can read leads to a stranger's words.

## GitHub's issues beside mek's

A repository can have both at once, so mek's own issues wait for no move: the first one is opened as 1 while
GitHub's are still imported.

- **mek's own** are written only in mek. No import touches their table.
- **GitHub's** keep coming in, and mek never changes their GitHub fields, as now. mek's own fields (blockers,
  route, decisions) can be set on them.

The owner decides for each repository when it stops following GitHub's issues, mek's own first. Nothing stops by
itself. The repository's owner does it, as an entry in the action log:

1. The import runs to its end, with comments, milestones, sub-issues and blockers.
2. In one transaction, `follows_github` becomes false and the import's cursor is closed. From then on `gh-12` is
   edited in mek like any other issue, and is still `gh-12`.
3. GitHub's issues are left as they are. The owner can turn them off there, so that nobody writes where
   nobody reads.

Following again is the undo. An imported issue or comment is kept as it was last imported (`imported`) at the first
change in mek of anything that came from GitHub: text, state, labels, milestone or a link GitHub set. In one
transaction, following again saves mek's text in `mek_issue_text`, puts each imported row back with its labels, links,
author's association and change time, empties `outside`, `accepted` and `imported`, and resumes the import where it
stopped, so GitHub's text and state win. Comments written in mek stay as they are. Nothing in mek is written to GitHub.
Stopping once more doesn't bring mek's edits back: they are in the history. `mek issue export` gives every issue in
GitHub's shape.

While a repository follows GitHub, mek refuses to change what came from there, and to undo such a change made earlier,
and every import empties `outside`.

**Rolling back mek.** A version that doesn't know `follows_github` would import over mek's edits of `gh-12`. So the
check in the import ships in a deploy of its own, before any version that can stop following.

## Numbers

The owner's decision (2027-01-01): `gh-12` for GitHub's issues and pull requests, and normal numbers for mek's own
issues, change requests (CRs) and the like. mek's issues and CRs share one sequence, as GitHub's issues and pull
requests do: `#12` in mek is always one thing, and a list of issues alone, or of CRs alone, has gaps.

| | GitHub's | mek's |
| --- | --- | --- |
| Shown as | `gh-12` | `12` |
| Given to | its issues and its pull requests | its issues, its CRs and the like |
| Given by | GitHub, as imported | mek: 1, 2, 3 and on |

And with them:

- **Each repository counts for itself.** An item keeps its number for good, and a deleted one's isn't used again.
- **A bare `#12` means what it meant where it was written**: mek's in text written in mek; GitHub's in the
  text of every `gh-` item, also once it is edited in mek, and in commits made while the repository's code was on
  GitHub, also once it has moved.
- **Where GitHub shows the text, mek's item is named by its full address**, never by a number: GitHub would link
  `#12` to its own. In Markdown the link's text is the item's title; a commit message, which GitHub shows as it
  is, has the bare address. mek writes these itself, and reads them to know which change names an issue.
  A title is escaped. It is left out where people who may not read the item would see it, and while it is
  outside text that nobody accepted: agents read what GitHub shows.
- **Addresses tell the two apart as well**: GitHub's are `/app/o/r/issues/gh-12` and `/app/o/r/pulls/gh-12`, and
  mek's `/app/o/r/issues/12` and `/app/o/r/crs/12`, each of which leads to the other when 12 is the other kind.
- **Links already in use** have the bare number and mean GitHub's: the app has served `/app/o/r/issues/12` and
  `/app/o/r/pulls/12` so far. From step 3 below mek writes only the new ones, and an old one leads to `gh-12` for as
  long as mek has no item 12 of its own. After that `/issues/12` opens mek's, with a link to `gh-12` if there is
  one. `/pulls/12` and everything under it always lead to `gh-12`: mek's CRs are never under `/pulls/`. A saved
  `/milestones/3` is treated as `/issues/12` is.
- **Milestones** have numbers of their own, on GitHub and in mek, so they are never named by number alone: "milestone
  `gh-3`" is GitHub's and "milestone 3" mek's, at `/app/o/r/milestones/gh-3` and `/milestones/3`.

## Tables

Each row starts with `tenant` and `repository`, and a write holds the repository's advisory lock, as
`mek_agent_event` does. Text from people is `text`, never `jsonb`, which refuses a NUL.

| Table | One row per | Holds |
| --- | --- | --- |
| `mek_issue` (built) | GitHub issue | the issue in GitHub's shape, state, when it changed, `accepted` and `accepted_entry`, the action log's entry that set it; new: `revision`, and `outside` and `imported`, both empty until it is edited in mek |
| `mek_native_issue` | issue of mek's own | the same columns as `mek_issue`, its author's mek account, and `outside` |
| `mek_issue_home` (built) | repository | the next number, for issues and CRs alike, `follows_github`, when that stopped, when its issues close |
| `mek_issue_comment` | comment | number, author, body, times, `revision`, `accepted`; `outside`; if imported, GitHub's id, `author_association` and `imported`, and `outside` is empty until it is edited in mek |
| `mek_issue_text` | replaced title or body | the text before an edit, by revision, with its `outside` and `accepted` |
| `mek_issue_link` (built) | link | `parent` or `blocked_by`, the other issue, in any repository of the tenant, and whether GitHub or mek set it |
| `mek_issue_own_history` (built) | replaced own fields | blockers, route and decisions before a write, by revision |
| `mek_issue_label` | label of an issue | its name, for filtering |
| `mek_label`, `mek_milestone` | label, milestone | name, color, description; title, description, state, due date |
| `mek_issue_check` | acceptance check | the job that must pass on main, and the commit and run where it last did |

- **mek's own in a table of their own.** `mek_issue`'s key is the number alone, and the version before writes by
  that key: with both series in it, its import would put GitHub's issue 12 over mek's 12.
- **Every table beside them names the series**, `gh` or `mek`, with the number. So do the routes, the
  `before` that pages a list of both, and the CLI.
- **The shape stays GitHub's**, for imported and new issues alike. One reader serves both tables, the app's
  screens show both, and an export is the rows as they are, each series in a file of its own.
- **`revision`** goes up with each edit. A write names the revision it read and is refused if another came
  first, as `Store::set_own` already does.
- **Links in a table**, not in `own`, because "ready" and "what does this block" ask from both ends. For one
  release both are written, so the version before still reads its own; this one reads the blockers from the table. There `#12` means GitHub's, as it does today;
  a link to an issue of mek's own is written only to the table, and only after that release. An import adds and removes only the links
  GitHub set, and doesn't copy them to `own`.
- **Claims aren't stored again.** `mek_agent_claim` will hold `gh-42` or `42` with its time limit. Today's name,
  `issue-42`, means GitHub's: the server reads it as `gh-42`, so that two agents can't hold one issue by two names.
  For one release `gh-42` is still kept as `issue-42` and shown as `gh-42`, so that the version before, after a
  rollback, sees who holds it. A claim or an event kept as `gh-42` from before is still found as that issue.
  The limit: against a rolled-back server, a claim renewed or released as `gh-42` is refused and another can take
  `gh-42`, until it lapses.
  `pull-42`, in the events of reviews, stays GitHub's too. "Ready" is open, with every blocker closed and no claim in force.
- **History is the action log.** Each write adds its `mek_action` row in the same transaction: who, for whom,
  under which grant, and how to undo it. An undo holds 4,096 bytes and a body more, so a text edit's undo names
  a revision in `mek_issue_text`, and an undo of mek's own fields one in `mek_issue_own_history`.
- **Text is checked as it is written**: cleaned by `mek_core::text`, refused if erk finds a secret, and at most
  65,536 characters, GitHub's own limit. Imported text is kept as GitHub has it and cleaned when shown.

## Whose words an agent reads

"Outside reports arrive as untrusted until a maintainer accepts them."

- **Text imported from GitHub** is judged at each read, by what GitHub says its author is to the repository
  (`author_association`): anything but owner, member or collaborator is outside. That value is stored in the same
  row and the same write as the text, a comment's with the comment, so a read never asks GitHub. While GitHub
  can't be reached nothing new arrives, and a missing or unknown value counts as outside. Every version stores
  it, so a rollback can't leave a wrong answer behind.
- **Text written in mek** is judged at each write, which sets `outside`: true when its writer is below `vetted` then,
  and also when the text before it was outside and not accepted. So a maintainer's small fix in a stranger's text
  doesn't make the rest trusted. The column's default is true. On an imported issue or comment that is later edited
  in mek, `outside` replaces GitHub's word, which describes the old text.
- **A maintainer accepts exactly what they saw.** Accepting sends a digest of the full title and the full body, each
  hashed as a field of its own, and is refused when either has changed since or was shown cut. It is kept in
  `accepted` and compared at each read, so a changed text is outside again. A new label changes nothing.
- **Editing isn't accepting.** When a maintainer edits outside text that nobody accepted, the result stays outside until
  it is accepted; the form offers "Save and accept" beside "Save". Each text in `mek_issue_text` is kept with whether
  it was outside and what was accepted, and an undo brings that back with it.
- Until then an agent gets the number, state, author and the fact that it is outside, never the title, the body or
  the labels' text. This holds for every answer an agent can get: lists, links, milestones, search and exports too.
  Replaced text (`mek_issue_text`) is for people only, accepted or not. People see outside text, marked.
- **Who counts as an agent**: a token with an agent's grant, and a person's token or an admin's sign-in sent with
  `x-mek-acting-as`, which `mek mcp` and `mek` without a terminal send. An agent that holds a person's token and doesn't
  say so can't be told from the person.
- A milestone's issues come from GitHub, not from the store, until step 7 below. What was accepted isn't looked up
  for them, so there an agent isn't told the words of an accepted issue either.
- Accepted text is still data: it keeps the `_untrusted` field that `mek mcp` puts on every answer.

## Closing

"Closed when the change that names it lands, or closed only when its acceptance checks pass on main", per
repository and per issue. A landing and a finished run on main are events mek already handles, so closing needs
no timer. An issue that names checks closes once each has passed on main at or after the landing; if main had no
run of one, the issue stays open and says which it waits for.

## Requests

`mek_stranger_request` ([requests.md](requests.md)) gets these columns:

| Column | For |
| --- | --- |
| `sender_account`, `sender_github` | the mek account or the GitHub id that sent it, once strangers can sign in; both empty means anonymous |
| `state` | `new`, `declined` or `became_issue` |
| `decided_by`, `decided_ms` | the maintainer, and when |
| `issue` | the number of the mek issue it became |
| `removal_key` | a digest of the key its sender can delete it with |
| `hidden_action`, `hidden_ms`, `hidden_until_ms`, `hidden` | a maintainer's deletion: the action log's entry, when, when the 7 days end (now, if an admin skips them), and whether it hides the request now |
| `sender_hidden_action`, `sender_hidden_ms`, `sender_hidden_until_ms`, `sender_hidden` | the same for its sender's own deletion |

**From a request to an issue.** A maintainer writes the issue in their own words, with the request beside the
form. The form starts empty and mek copies nothing: the author is the maintainer, so agents may read it. That is
the one way across, and only a person has it; the e2e test that asks every route with every agent token for a
request's text gets this case too.

**A reply** is a row of its own in a `mek_stranger_reply` table, read only by the sender and maintainers. It needs
a signed-in sender.

**Kept until deleted, and then hidden.** The owner's decisions (2027-01-01): a request is kept "until you delete it", and
deleting has a "short wait and can always undo - the record isn't expunged, just hidden from all but repo admins and
operators". Nothing expires, and mek never drops a request to make room. The rest of this section, such as the limits,
the ways to delete and what exactly is hidden from whom, is mek's reading.

**When there is no room.** The limits keep strangers from filling the store:

| Limit | Past it |
| --- | --- |
| a title of 200 characters and a body of 4,000 | 400, as now |
| 1,000 requests in a repository, 3,000 in a tenant, without the deleted ones within their own limit | 429 `full`: "There is no room for more requests here. Yours wasn't kept." |
| 20 from one client to one repository in 30 days, 100 from its network; counted in memory, so from zero after a restart | 429 `too_many`: "This repository has had too many requests from your address or network. This one wasn't kept: try again in some weeks." |
| 5,000 deleted requests in a repository, 15,000 in a tenant | a deletion still hides the request, but makes no room |

- At 4 bytes a character, the most UTF-8 uses, a tenant's 3,000 requests are at most about 50 MB of text, and its
  15,000 deleted ones about 250 MB more.
- Both refusals say that the request wasn't kept. The price is that a patient stranger can tell which repositories mek
  serves.
- Decided requests count until they are deleted. Deleted ones are still stored, so they have a limit of their own, and
  a larger one: deleting makes room for new requests, and a stranger still can't fill the store.
- **Deleting is never refused.** Past the limit of deleted ones it still hides the request at once, but makes
  no room. The rule, worked out at each new request: the ones not deleted plus the deleted ones past 5,000 must be under
  1,000, and the same for the tenant with 15,000 and 3,000. The answer to a maintainer says so, and that an admin can ask mek's
  operators to raise the limit. A sender's answer is the same as always, as their request is hidden either way.
- **Restoring is never refused** either, also past the first limit: new requests are then refused until there is room.
- Admins see how many there are of how many, for both, and a warning from 80% on. It is worked out when they look,
  never on a timer.

**Deleting.** A maintainer deletes one request, those they picked, all declined ones, all older than a date, all from one
signed-in sender, or all of a repository's. Anonymous requests have no sender to go by, and mek stores no address, so
those are picked by hand or by date.

- Every deletion is asked a second time, with the number, and covers exactly the requests counted then: one that
  arrives in between stays.
- **It is hidden at once**: from every list, count and answer, for everyone but those named here, and its replies with
  it. Its signed-in sender sees "deleted by a maintainer" in its place. An agent never sees a request, deleted or not.
- **For 7 days** the maintainer who deleted it can take it back, and so can any admin of the repository. The length is
  mek's pick and can be configured; the owner said "short". An admin can skip what is left of it, which only hides the
  request from that maintainer sooner.
- **The repository's admins and mek's operators** can see it and restore it at any time, from the start. After the
  7 days they are the only ones. Nothing has to
  happen when the 7 days are over: each read compares `hidden_until_ms` with the clock. No row is ever removed by this, and no
  timer wakes the database.
- **Operators** otherwise can't read what a project holds ([platform.md](platform.md)). The owner's words make this an
  exception. Each time an operator opens deleted requests, that is logged too.
- **It can always be undone**, so it isn't an irreversible action. Each deletion and each restoring is an entry in the
  action log: who, when and how many, never a word of a request. The hidden rows name the entry, so one undo brings back
  all that it hid. They keep that number after a restore, so that the restore can be undone too. Only the requests' store
  writes these entries, under a verb of their own, in one transaction with the rows.
- **A maintainer's deletion and the sender's are kept apart**, and either one hides the request: taking one back doesn't
  undo the other. A second deletion of the same kind changes nothing. An admin can restore against the sender's wish; the
  question says so first, and the action log records it.
- **The button and the question say what happens**: "Delete: hidden from everyone but this repository's admins and mek's
  operators, who can restore it. You can take it back for 7 days." Never "permanently", and never that the text is gone.
- **Text that really has to go** is removed by the two exceptions [platform.md](platform.md) has for it: a secret purge
  for a secret, a legal takedown for a legal demand, such as a person's right to have their data erased. An admin or an
  operator does it, with the second confirmation and the wait those have, and entries in the action log.
  - Only such a removal sets `mek.delete_requests` (step 1 below), and so do the purge of a removed repository and the
    deletion of an account. The latter needs a version that sets it in the same transaction, deployed before requests
    name an account: otherwise the trigger skips the cascade's rows and the requests stay.
  - The ids of removed rows are kept in `mek_request_deleted`, never a word of them. The database's provider can restore
    an earlier state for as long as its history goes back, and `docs/hosting.md` is to say how long that is. After such a
    restore these ids, saved before it, are removed again before mek serves, and the counter for new ids is moved past
    the highest of them.
- An issue that came from a request stays: it is the maintainer's own words.

**A sender's own request.** Who sent a request may delete it, whatever a maintainer decided on it, without giving a
reason. It works the same way: hidden at once from everyone else, for 7 days theirs to take back, and still there for the
admins and the operators, who see that its sender deleted it. The question
says so: "Your request will be hidden, not erased. This repository's admins and mek's operators can still see it. To have
it erased, ask them." With it is how to reach them.

- **Signed in**, they see their requests and delete them, one or all. Deleting the account removes them, as [accounts.md](accounts.md)
  says of everything kept for an account ([Open](#open)). The action log says that the sender did it, without
  the name, which needs an entry with an actor that has none.
- **Anonymous**, they get a key with the answer to sending, shown once. Whoever has the key can delete that request, take
  that back, and do nothing else. mek stores only the key's digest. Every 202 has a key, also where nothing was kept, and
  using a key always gets the same answer, so neither tells what mek keeps. The answer is worded for that: "If this key's
  request was deleted in the last 7 days, it is back."
- **Without the key**, they ask the repository's maintainers, or who runs mek, and say what the request said. That is
  also the way for a person whom somebody else's request is about, and for a demand to erase it.

A repository that is removed takes its requests with it when it is purged, after the 30 days that
[PRODUCT.md](../PRODUCT.md) gives every removed repository, and its export leaves them out.

## Who may do what

| Action | Least level |
| --- | --- |
| send a request, delete one's own | stranger |
| open an issue, comment, edit one's own text | vetted |
| label, assign, link, close, reopen | collaborator |
| accept outside text, decide or delete requests, edit another's text | maintainer |
| see and restore deleted requests at any time, skip the wait, remove one's text for a secret or a legal demand | admin, and mek's operators |
| stop following GitHub's issues, follow them again | the repository's owner |

An agent may do what its grant names, never more than its person, and never the last three rows. Until mek has
per-repository readers, the app's routes are for admins signed in through Cloudflare Access, as now, and with a token of
`MEK_API_TOKENS` a person with any role in the tenant reads, and an agent with `issues:read`. A write also needs
their GitHub sign-in, whose login the action log names. No grant names a write to an issue yet, so the routes refuse
an agent; the store logs one under its grant. Accepting is refused to an agent by the store too.

## Built

- The issue store with GitHub's issues and mek's own fields (`crates/mek-issues`, migration `000041_issues`), its
  import and its two routes.
- Requests: sending, limits, keeping them for good, the maintainers' route, and deleting and restoring
  ([requests.md](requests.md)).
- `mek_issue_home`, and an import that leaves alone a repository that stopped following GitHub (migration
  `000055_issue_home`). No server can stop one yet.
- Agents' claims and events (`crates/mek-agents`, migration `000038_agents`).

## Next

One pull request each, in this order. Each works without the ones after it.

1. Requests that never expire, and both refusals (built, migration `000050_requests_kept`). Live before 2027-01-17:
   the version before it deletes a request older than 30 days when the tenant's next one is kept, and the oldest can
   be from 2026-12-18.
   - Its migration adds a trigger that skips every deletion whose transaction hasn't set `mek.delete_requests`, which
     nothing does yet. So a rollback keeps the old requests. The old version doesn't show them, but counts them, so it
     can answer `full` while it shows few.
   - The trigger stays: deleting a request never removes a row, so it also keeps a mistake in later code from doing it.
     The down migration drops it and its function.
2. (Built, migration `000052_requests_deleted`, [requests.md](requests.md#deleting-them).) The maintainers' route, paged, so that every kept request can be read; deleting one, those picked, those older than a
   date, or all, which hides them; restoring; and the limit of deleted ones. A rollback to step 1 shows
   maintainers the deleted ones again, and counts them, so it can answer `full`, until mek goes forward.

   And (built, migration `000053_requests_removed`) mek's operators reading and restoring deleted ones, and removing a
   request's text for a secret or a legal demand ([requests.md](requests.md#removing-a-requests-text)).
3. (Built.) `gh-12` for GitHub's issues and pull requests, and its milestones, in the CLI, the routes, the app's
   addresses, agents' claims and the `/runs/` page. A bare number is still read as GitHub's everywhere. Not changed:
   the `/repos/…` routes, which are GitHub's own shape; the numbers in JSON (`--json`, the app's API, a review's
   `pull`); what mek writes to GitHub, where `#12` is GitHub's; the action log's `owner/name#12`; and the commands
   that aren't built.
4. (Built, migration `000055_issue_home`.) `mek_issue_home`, and an import that leaves alone a repository that stopped
   following. It has to be deployed before step 9. The store can stop a repository and follow it again, for its tests:
   nothing in the server does either, and the numbers and the closing rule aren't read yet.
5. (Built, migration `000056_issue_own`.) Writes to mek's own fields (blockers, route, decisions), with links in
   their table: `POST .../issues/{number}/own` and `.../own/{entry}/undo`, each in the action log as `issue.fields`
   on `owner/name#gh-12`. A blocker is an issue of the same owner. The release after this one stops writing the
   links to `own`.
6. (Built, migration `000057_issue_accepted`.) Working out who is outside, and accepting, in the routes:
   `POST .../issues/{number}/accept` and `.../accept/{entry}/undo`, in the action log as `issue.accept`. And `mek issue
   list` and `view` in the CLI and MCP, with the routes they ask, `/api/repos/{owner}/{repo}/issues`. The app marks what is
   outside; its button for accepting comes with the forms of step 8, and has to show the text as it is, not rendered: Markdown
   hides comments and the addresses of links. Undoing an acceptance puts back the one before it, so if the issue has that
   earlier text again, agents can read it again: the button for undoing has to say so.
7. Comments, labels, milestones, sub-issues and GitHub's blocked-by in the import and the store. Milestones are then
   read from the store.
8. mek's own issues: `mek_native_issue`, opening, editing and closing, with history and undo. mek's own
   repository goes first. With its forms, the app's buttons for accepting and for undoing that, as step 6 says.
9. Stopping following GitHub's issues: the last import, edits of `gh-12`, the export.
10. The "ready" view, acceptance checks and closing.
11. Requests in the app, deciding them (and deleting all declined ones), from a request to an issue, and the key an
    anonymous sender deletes one with. Replies, a sender's own list and deleting by sender follow once strangers
    sign in.

**Very low priority: syncing both ways.** Nothing above rules it out: issues keep GitHub's shape, and imported
issues and comments keep GitHub's ids. It would still need writes to GitHub, a rule for two edits of one field,
and a record of which `gh-` number each of mek's issues has there.

## Open

For the owner. It holds up no step until strangers can sign in.

- **What happens to a person's requests when they delete their account.** This page keeps to what
  [accounts.md](accounts.md) says: everything kept for the account goes with it. But the owner says that a deleted
  request isn't expunged. Nothing before strangers can sign in stores who sent
  a request.
