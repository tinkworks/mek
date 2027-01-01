# Issues and requests: how mek stores them

The owner's decision (2027-01-01): mek keeps its own issues, in its own store. Syncing with GitHub both ways
stays a possible later feature at very low priority; nothing here waits for it or depends on it.

The rest of this page is a proposal, except what it quotes from [platform.md](platform.md) and
[PRODUCT.md](../PRODUCT.md). What is built is in [Built](#built); the choices left to the owner are in
[Open](#open).

## Two stores

| | Issues | Requests |
| --- | --- | --- |
| Written by | people from `vetted` up, and agents under a grant | anyone, with no role |
| Read by | those who may read the repository's issues, and their agents | people with `maintain` or `admin`; never an agent |
| Kept | for as long as the repository | 30 days, until the owner decides |
| Tables | `mek_issue` and those beside it | `mek_stranger_request` |

No key, view or query joins them. An issue that came from a request doesn't name it: only the request's row
says which issue it became, so nothing an agent can read leads to a stranger's words.

## Who is primary

One row per repository says where its issues live: `github` (every repository today) or `mek`.

- **`github`**: mek imports GitHub's issues and never changes their GitHub fields, as now.
- **`mek`**: mek's rows are the issues. No import runs, so nothing on GitHub can overwrite them.

A maintainer moves a repository once, and the move is an entry in the action log:

1. The import runs to its end, with comments, milestones, sub-issues and blockers.
2. In one transaction: `primary` becomes `mek`, the import's cursor is closed and the number counter is set.
3. GitHub's issues are left as they are. The owner can turn them off there, so that nobody writes where
   nobody reads.

Moving back isn't offered: it would need writes to GitHub. `mek issue export` gives every issue in GitHub's
shape instead.

**Rolling back mek.** A version that doesn't know `primary` would import over mek's own edits. So the check in
the import ships in a deploy of its own, before any version that can move a repository.

## Numbers

Imported issues keep their number, so `#52` in an old commit still means issue 52. While a repository's pull
requests are still GitHub's, GitHub goes on handing out numbers, and a new mek issue must not take one.
Proposed: mek's counter starts at the next multiple of 100,000 above GitHub's highest number, plus one: after
`#663` comes `#100001`. An issue has one number for good, and a deleted one's isn't used again.

## Tables

Each row starts with `tenant` and `repository`, and a write holds the repository's advisory lock, as
`mek_agent_event` does. Text from people is `text`, never `jsonb`, which refuses a NUL.

| Table | One row per | Holds |
| --- | --- | --- |
| `mek_issue` (built) | issue | the issue in GitHub's shape, state, when it changed; new: `revision`, `outside`, `accepted_revision` |
| `mek_issue_home` | repository | `primary`, the next number, when it moved, when its issues close |
| `mek_issue_comment` | comment | number, author, body, times, GitHub's id if imported, and the same three columns |
| `mek_issue_text` | replaced title or body | the text before an edit, by revision |
| `mek_issue_link` | link | `parent` or `blocked_by`, and the other issue, in any repository of the tenant |
| `mek_issue_label` | label of an issue | its name, for filtering |
| `mek_label`, `mek_milestone` | label, milestone | name, color, description; title, description, state, due date |
| `mek_issue_check` | acceptance check | the job that must pass on main, and the commit and run where it last did |

- **The shape stays GitHub's**, for imported and new issues alike. One reader serves both, the app's screens
  don't change when a repository moves, and an export is the rows as they are.
- **`revision`** goes up with each edit. A write names the revision it read and is refused if another came
  first, as `Store::set_own` already does.
- **Links in a table**, not in `own`, because "ready" and "what does this block" ask from both ends. For one
  release both are written, so the version before still reads its own.
- **Claims aren't stored again.** `mek_agent_claim` holds `issue-42` with its time limit. "Ready" is open, with
  every blocker closed and no claim in force.
- **History is the action log.** Each write adds its `mek_action` row in the same transaction: who, for whom,
  under which grant, and how to undo it. An undo holds 4,096 bytes and a body more, so a text edit's undo names
  a revision in `mek_issue_text`.
- **Text is checked as it is written**: cleaned by `mek_core::text`, refused if erk finds a secret, and at most
  65,536 characters, GitHub's own limit. Imported text is kept as GitHub has it and cleaned when shown.

## Whose words an agent reads

"Outside reports arrive as untrusted until a maintainer accepts them."

- `outside` is set when the author was below `vetted` at the time of writing, or, for an import, when GitHub
  calls them anything but owner, member or collaborator. The column's default is true: a row written by a
  version that doesn't know it is outside.
- A maintainer accepts one issue or comment at one revision. A later edit by an outside author is outside again.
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
| `issue` | the number it became |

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
| accept outside text, decide a request, edit another's text, move a repository to mek | maintainer |

An agent may do what its grant names, never more than its person, and never the last row. Until mek has
per-repository readers, every route is for admins signed in through Cloudflare Access, as now.

## Built

- The issue store with GitHub's issues and mek's own fields (`crates/mek-issues`, migration `000041_issues`), its
  import and its two routes.
- Requests: sending, limits and the maintainers' route ([requests.md](requests.md)).
- Agents' claims and events (`crates/mek-agents`, migration `000038_agents`).

## Next

One pull request each, in this order. Each works without the ones after it.

1. `mek_issue_home`, and an import that refuses a repository whose issues are mek's. Deployed before step 6.
2. Writes to mek's own fields (blockers, route, decisions), with links in their table.
3. `outside` and accepting, in the routes, the CLI and MCP.
4. Comments, labels and milestones in the import and the store. Milestones are then read from the store.
5. Opening, editing and closing issues, with history and undo.
6. Moving a repository: the last import, the numbers, the export. mek's own repository goes first.
7. The "ready" view, acceptance checks and closing.
8. Requests in the app, and from a request to an issue. Replies follow once strangers sign in.

**Very low priority: syncing both ways.** Nothing above rules it out: issues keep GitHub's shape, and imported
issues and comments keep GitHub's ids. It would still need writes to GitHub, a rule for two edits of one field,
and a mapping of numbers.

## Open

For the owner, each with what this page assumes until then:

- **Numbers for new issues**: a gap of 100,000, as above. The other way is to wait until a repository's changes are
  mek's too, then count on from GitHub's highest number.
- **How long requests are kept**: 30 days.
- **When each repository moves**: none until the owner says so; mek's own first.
