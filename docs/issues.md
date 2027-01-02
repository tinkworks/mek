# Issues and requests: how mek stores them

The owner's decision (2027-01-01): mek keeps its own issues, in its own store. Syncing with GitHub both ways
stays planned at very low priority; nothing here waits for it or depends on it. GitHub's
items and mek's are numbered apart: GitHub's issues and pull requests are `gh-12` in mek, and mek's own issues and
change requests have normal numbers.

The rest of this page is a proposal, except what it quotes from [platform.md](platform.md) and
[PRODUCT.md](../PRODUCT.md). What is built is in [Built](#built); the choices left to the owner are in
[Open](#open).

## Two stores

| | Issues | Requests |
| --- | --- | --- |
| Written by | people from `vetted` up, and agents under a grant | anyone, with no role |
| Read by | those who may read the repository's issues, and their agents | people with `maintain` or `admin`; never an agent |
| Kept | for as long as the repository | 30 days, until the owner decides |
| Tables | `mek_issue` (GitHub's), `mek_native_issue` (mek's) and those beside them | `mek_stranger_request` |

No key, view or query joins them. An issue that came from a request doesn't name it: only the request's row
says which issue it became, so nothing an agent can read leads to a stranger's words.

## GitHub's issues beside mek's

A repository can have both at once, so mek's own issues wait for no move: the first one is opened as 1 while
GitHub's are still imported.

- **mek's own** are written only in mek. No import touches their table.
- **GitHub's** keep coming in, and mek never changes their GitHub fields, as now. mek's own fields (blockers,
  route, decisions) can be set on them.

When a repository is done with GitHub's issues, a maintainer stops following them, once, as an entry in the
action log:

1. The import runs to its end, with comments, milestones, sub-issues and blockers.
2. In one transaction, `follows_github` becomes false and the import's cursor is closed. From then on `gh-12` is
   edited in mek like any other issue, and is still `gh-12`.
3. GitHub's issues are left as they are. The owner can turn them off there, so that nobody writes where
   nobody reads.

Following again isn't offered: it would overwrite mek's edits. `mek issue export` gives every issue in GitHub's
shape instead.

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

Proposed, beyond those decisions:

- **Each repository counts for itself.** An item keeps its number for good, and a deleted one's isn't used again.
- **A bare `#12` means what it meant where it was written**: mek's in text written in mek; GitHub's in the
  text of every `gh-` item, also once it is edited in mek, and in commits made while the repository's code was on
  GitHub, also once it has moved.
- **Where GitHub shows the text, mek's item is named by its full address**, never by a number: GitHub would link
  `#12` to its own. In Markdown the link's text is the item's title; a commit message, which GitHub shows as it
  is, has the bare address. mek writes these itself, and reads them to know which change names an issue.
  A title is escaped, and left out where people who may not read the item would see it.
- **Addresses tell the two apart as well**: GitHub's are `/app/o/r/issues/gh-12` and `/app/o/r/pulls/gh-12`, and
  mek's `/app/o/r/issues/12` and `/app/o/r/crs/12`, each of which leads to the other when 12 is the other kind.
- **Links already in use** have the bare number and mean GitHub's: the app has served `/app/o/r/issues/12` and
  `/app/o/r/pulls/12` so far. From step 1 below mek writes only the new ones, and an old one leads to `gh-12` for as
  long as mek has no item 12 of its own. After that `/issues/12` opens mek's, with a link to `gh-12` if there is
  one. `/pulls/12` always leads to `gh-12`: mek's CRs are never under `/pulls/`.
- **Milestones** have numbers of their own, on GitHub and in mek, so they are never named by number alone: "milestone
  `gh-3`" is GitHub's and "milestone 3" mek's, at `/app/o/r/milestones/gh-3` and `/milestones/3`.

## Tables

Each row starts with `tenant` and `repository`, and a write holds the repository's advisory lock, as
`mek_agent_event` does. Text from people is `text`, never `jsonb`, which refuses a NUL.

| Table | One row per | Holds |
| --- | --- | --- |
| `mek_issue` (built) | GitHub issue | the issue in GitHub's shape, state, when it changed; new: `revision`, `accepted` |
| `mek_native_issue` | issue of mek's own | the same columns as `mek_issue`, its author's mek account, and `outside` |
| `mek_issue_home` | repository | the next number, for issues and CRs alike, `follows_github`, when that stopped, when its issues close |
| `mek_issue_comment` | comment | number, author, body, times, `revision`, `accepted`; GitHub's id and `author_association` if imported, else `outside` |
| `mek_issue_text` | replaced title or body | the text before an edit, by revision |
| `mek_issue_link` | link | `parent` or `blocked_by`, the other issue, in any repository of the tenant, and whether GitHub or mek set it |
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
  release both are written, so the version before still reads its own. There `#12` means GitHub's, as it does today;
  a link to an issue of mek's own is written only to the table, and only after that release. An import adds and removes only the links
  GitHub set, and doesn't copy them to `own`.
- **Claims aren't stored again.** `mek_agent_claim` will hold `gh-42` or `42` with its time limit. Today's name,
  `issue-42`, means GitHub's: the server reads it as `gh-42`, so that two agents can't hold one issue by two names.
  `pull-42`, in the events of reviews, stays GitHub's too. "Ready" is open, with every blocker closed and no claim in force.
- **History is the action log.** Each write adds its `mek_action` row in the same transaction: who, for whom,
  under which grant, and how to undo it. An undo holds 4,096 bytes and a body more, so a text edit's undo names
  a revision in `mek_issue_text`.
- **Text is checked as it is written**: cleaned by `mek_core::text`, refused if erk finds a secret, and at most
  65,536 characters, GitHub's own limit. Imported text is kept as GitHub has it and cleaned when shown.

## Whose words an agent reads

"Outside reports arrive as untrusted until a maintainer accepts them."

- **Of an imported issue or comment** it is worked out at each read, from what GitHub says its author is to the
  repository (`author_association`): anything but owner, member or collaborator is outside, and so is none at all.
  Every version stores that with the text, so a rollback can't leave a wrong answer behind.
- **Of mek's own** it is stored in `outside` as it is written: true when the author is below `vetted` then. The
  column's default is true.
- A maintainer accepts one issue or comment as it reads then: `accepted` is a digest of its title and body, compared
  at each read. So a changed text is outside again, whichever version imported it, and a new label changes nothing.
  A maintainer's own edit in mek accepts the text as it then reads.
- Until then the CLI and MCP give an agent its number, state, author and the fact that it is outside, never its
  title, body or labels' text. People see it, marked.
- Accepted text is still data: it keeps the `_untrusted` field that `mek mcp` puts on every answer.

## Closing

"Closed when the change that names it lands, or closed only when its acceptance checks pass on main", per
repository and per issue. A landing and a finished run on main are events mek already handles, so closing needs
no timer. An issue that names checks closes once each has passed on main at or after the landing; if main had no
run of one, the issue stays open and says which it waits for.

## Requests

`mek_stranger_request` stays as it is ([requests.md](requests.md)), with these columns added:

| Column | For |
| --- | --- |
| `sender` | the mek account or GitHub id that sent it, once strangers can sign in; empty means anonymous |
| `state` | `new`, `declined` or `became_issue` |
| `decided_by`, `decided_ms` | the maintainer, and when |
| `issue` | the number of the mek issue it became |

**From a request to an issue.** A maintainer writes the issue in their own words, with the request beside the
form. The form starts empty and mek copies nothing: the author is the maintainer, so agents may read it. That is
the one way across, and only a person has it; the e2e test that asks every route with every agent token for a
request's text gets this case too.

**A reply** is a row of its own in a `mek_stranger_reply` table, read only by the sender and maintainers. It needs
a signed-in sender.

**Removing one** deletes the row at once. Expired ones are still deleted when the tenant's next request is kept,
never on a timer.

## Who may do what

| Action | Least level |
| --- | --- |
| send a request | stranger |
| open an issue, comment | vetted |
| label, assign, link, close, reopen | collaborator |
| accept outside text, decide a request, edit another's text, stop following GitHub's issues | maintainer |

An agent may do what its grant names, never more than its person, and never the last row. Until mek has
per-repository readers, every route is for admins signed in through Cloudflare Access, as now.

## Built

- The issue store with GitHub's issues and mek's own fields (`crates/mek-issues`, migration `000041_issues`), its
  import and its two routes.
- Requests: sending, limits and the maintainers' route ([requests.md](requests.md)).
- Agents' claims and events (`crates/mek-agents`, migration `000038_agents`).

## Next

One pull request each, in this order. Each works without the ones after it.

1. `gh-12` for GitHub's issues and pull requests, and its milestones, in the CLI, the routes, the app's addresses,
   agents' claims and the `/runs/` page. The app's screens have it already.
2. `mek_issue_home`, and an import that leaves alone a repository that stopped following. Deployed before step 7.
3. Writes to mek's own fields (blockers, route, decisions), with links in their table.
4. `outside` and accepting, in the routes, and `mek issue list` and `view` in the CLI and MCP.
5. Comments, labels, milestones, sub-issues and GitHub's blocked-by in the import and the store. Milestones are then read from the store.
6. mek's own issues: `mek_native_issue`, opening, editing and closing, with history and undo. mek's own
   repository goes first.
7. Stopping following GitHub's issues: the last import, edits of `gh-12`, the export.
8. The "ready" view, acceptance checks and closing.
9. Requests in the app, and from a request to an issue. Replies follow once strangers sign in.

**Very low priority: syncing both ways.** Nothing above rules it out: issues keep GitHub's shape, and imported
issues and comments keep GitHub's ids. It would still need writes to GitHub, a rule for two edits of one field,
and a record of which `gh-` number each of mek's issues has there.

## Open

For the owner, each with what this page assumes until then:

- **How long requests are kept**: 30 days.
- **When each repository stops following GitHub's issues**: none until the owner says so; mek's own first.
