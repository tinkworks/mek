# Product

The product context for mek's interface, in the shape [Impeccable](https://impeccable.style) reads
(`/impeccable init` writes this file; this one was written by hand first). A proposal until the owner
says otherwise. What mek is and what was decided: [docs/design.md](docs/design.md),
[docs/platform.md](docs/platform.md).

## What mek is, to the people who use it

mek answers one question for every change: may this merge? It answers from what it already knows when
it can, runs the rest, and says why in a sentence.

## Primary persona: the agent operator

Every surface is designed for this person first. Others come later (below).

**Who.** A developer who runs agents (waaagh, Hive, GitHub's) that open most of the changes in their
repositories. They are away for hours at a time. They wrote few of the lines and can't read them all;
they decide what to trust.

**Alone or on a team.** Many operators are solo developers with no second person to review: they count
on themselves, their own agents, or a review service such as CodeRabbit. mek must work as well for
them as for a team ([Review](#review)).

**How many.** It depends on the plan, from a free tier with a few repositories and one worker to paid
plans with as much concurrency as they buy. The same screens serve ten open changes and hundreds: what
needs the operator stays on top, and the rest groups by repository, state and agent.

**What they hire mek for.** To merge what is right without looking, and to show them only what needs
them. mek's verdict replaces reading every diff and watching every CI run.

**The moments that matter, in order of how often they happen:**

1. **Coming back.** "What happened while I was away?" What merged, what is red and why, what waits on
   me. One screen, newest decision first, read in under a minute.
2. **A red change.** Which check, which line, and whose problem: the change, main, or mek. What happens
   next without me (the agent fixes forward) and whether I need to act.
3. **Main went red.** Which merge broke it, the issue mek opened, and that merging goes on.
4. **Waiting on me.** An approval the repository's settings ask for, or a blocking review finding the
   agent disputes. These reach the operator wherever they are ([Notifications](#notifications));
   nothing else interrupts them.
5. **Money.** What this month cost and what it will cost at this pace, item by item: concurrency, and
   each cost mek passes on (machines, cache, storage). What reuse saved, what the same work would have
   cost on GitHub, and what happens at the limit, before it happens.

**What earns trust.** The verdict is right. Every answer says where it came from: ran, reused from
which result, deferred to GitHub's runners, over the limit, quarantined. Numbers are true and say when
they were measured. Progress shown is real progress.

**What breaks it.** A red with no reason. A green that was wrong. A wait with nothing to look at. A
setting whose source can't be found. Agent text styled as if a person wrote it. A surprise bill.

**Performance.** One second from `git push` to the final verdict is the promise. Every screen opens
from what mek already knows; nothing the operator asks for waits on GitHub's API when mek has the
answer.

## Where they meet mek

- **The check on GitHub.** The `mek` check's title and text: the first thing most operators read.
  Mode: Read, short.
- **The command line and MCP.** `mek pr checks`, `mek run why`; the same answers for agents. Its
  commands mimic `gh`'s, so what an operator or agent knows of `gh` works on `mek`.
- **The app, on the web and the desktop, built with Rune.** The triage queue for "coming back", a
  change's verdict, main's history, money. Mode: Operate. The web app on a laptop and the desktop app
  come first and have the same features: nothing exists in one and not the other. Each may add what
  its platform does natively (notifications, a menu bar, keyboard shortcuts), never a feature.
- **Responsive from the start** (owner, 2026-12-17). The same web app lays itself out for a phone, a
  tablet and a small desktop window, so a phone browser works before any native mobile app. A phone
  gets one column, the tab list as one row at the top and full-screen sheets, and the primary action
  within reach; a tablet gets the tab list as a sidebar. Native mobile apps come last, for "waiting
  on me" and "main went red" first, when the operator is away from a laptop.

## How mek is laid out

Four scopes, each a breadcrumb level with its own tabs and its own settings (owner, 2026-12-17,
after GitHub's layout; its tabs are in the one tab list below):

- **You:** Inbox (home), Changes, Issues, Milestones, Repositories (with saved views) and Agents, across
  every organization. The top bar holds the breadcrumb, one search-and-command field, Create, the inbox
  and the person.
- **Organization:** Overview, Repositories, Milestones, Agents, People, Security, Insights, Billing, Settings.
- **Directory** (optional): Overview, Repositories, Settings, its values inherited by what is under it.
- **Repository:** Overview (its state), Code, Changes (each with Overview, Review, Checks and Files),
  Issues, Milestones (each milestone's issues closed, ready, claimed and blocked, the least done first), Checks (main, the queue, the pipeline), Agents, Security, Insights, Settings.

The breadcrumb is the switcher at every level. Settings are grouped the same way at every scope
(General, Access, Policies, Limits, Integrations), as sections of one page (on a phone, the first
open and the rest a tap away), and show which scope
each value comes from. A tab shows a count only when it means something needs the person.

**A change's files answer whether it can merge** (owner, 2026-12-18, from three explored
directions). Files opens on that question and, under it, what answers it: the checks (and how many
were reused), who wrote the lines, and the rule that asks for a person, which opens the review. The
files that need you come first, each saying what it asks of you; the ones the checks settled and the
generated ones wait behind a fold each. Choosing a file opens its diff in place, one at a time, with two thin marks
beside each line number: who wrote the line (an agent or a person) and whether a test ran it on this
push. Review's diff uses the same marks. The change's Overview is its story: the ask, each push,
the checks run or reused, what review found, and what waits now; the latest three steps show and the
earlier ones wait behind one fold. Each of mek's words (a grant, agent lines, reuse, a blocking note) is said in
a quiet line under the step where it first happens, not in a glossary.

**One tab list, and split panes** (owner, 2026-12-17). The app has exactly one tab list: a sidebar
on the left from a tablet up, or one row at the top on a phone, never both, and never a second row
of tabs inside a surface. From a tablet up each person chooses the sidebar or the row at the
top, from the You menu or the command palette (owner, 2026-12-18); a phone's is always the row.

**What the tab list pins depends on the person** (owner, 2026-12-18). A solo developer mostly wants
their open changes and how their milestones are going; a team or an enterprise wants more tools at
hand. So the list shows a few pinned tabs, then "More" over the rest, and every tab stays in the
command palette. A person starts from a preset (`mek_ux::nav::PRESETS`): Solo (Changes, Milestones,
Inbox; a new person's), Team, Admin, or Everything (the scope's tabs, then yours, nothing folded).
From "Customize navigation" (the sidebar, the You menu or the palette) they pin, unpin and reorder;
their list is kept in their session, and an organization's `nav` setting says which preset a new member starts on. A pin is a surface or a saved view of one (`mek_ux::nav::VIEWS`: the changes waiting on you, agents' changes, blocked or claimed issues), whose filter is the surface's own command's (`mek pr list --waits you`), so the list is the same from the app, the command line and an agent. A pin names a surface, not a route: it opens at the scope the
person is at, or the nearest broader one, so Changes in a repository is that repository's and the
list never shows a surface twice. A change's own tabs (Overview, Review, Checks, Files) always lead
inside a change, and the open tab shows wherever it is. Arranging the list is the app's own action,
like the panes, not a `mek` command.

**Your word for a change** (owner, 2026-12-19). Sign-up asks each person whether they call a proposed
change a change request (mek's word) or a pull request, and every label that names one says theirs:
tabs, titles, actions, the palette ("Pull requests", "New pull request"). They switch it from the You
menu or the palette; the account keeps it once the app signs in (docs/accounts.md). Commands keep their names (`mek pr ...`).
What a surface used to switch with tabs of its own is content: settings' groups are sections, and
review's lens and your repositories' saved views are a choice that opens in place.

Any view can be put beside any other at any time, to compare things or keep one in sight:

- **Split right or down** from a pane's slim header, the command palette or a key. The new pane
  starts as a copy of the view, its selection, lens and folds included, and has the focus; from
  then on each pane keeps its own. Choosing a tab opens it in the focused pane.
- **Panes form a tree of splits** at equal shares, separated by thin gutters that drag (or take the
  arrow keys) to share the space differently, with the one corner radius. At most six panes.
- **The header** names the pane's view. On the focused or pointed-at pane it shows split right,
  split down, maximize (a toggle that shows the pane alone) and close; closing gives the space back
  to the neighbor. The tab list, the breadcrumb, the address and the keys follow the focused pane;
  a press in a pane or a key moves the focus. Moving the focus is no step for Back; opening
  something in a pane is.
- **Pane keys are a terminal's** (owner, 2026-12-18): Cmd-D splits right, Shift-Cmd-D splits
  down and Cmd-W closes the focused pane, closing the window when it is the last (Ctrl elsewhere),
  on the web and the desktop. A browser tab keeps Cmd-W for itself, so each of these also has a
  chord under one prefix, Cmd-\ then a plain key, as the other pane keys have.
- **Each pane lays out for its own width**: a narrow pane gets the phone's or the tablet's layout.
  The screen keeps one filled button, the focused pane's, and at most one modal sheet: in a split,
  a pane's detail opens inside the pane. Panes change in the next frame.
- **A phone shows the focused pane alone**, and offers no split. Its tab row shows Search, the first
  few tabs and "More".
- **mek remembers your windows** (owner, 2026-12-18). The panes, what each showed, the focus, the
  tab list's place and the theme are a session of yours on mek's server, which resumes where you left
  off from the web, the desktop or `mek session view` (docs/sessions.md). Only where the panes were
  is kept, never what they showed. The app sends its windows once it signs in (#63).
- **Arranging panes is not a mek command.** It changes only what one window shows, so it is the
  app's own action, in the palette and the keymap like opening the palette, and outside mek-ux's
  actions, which are each a `mek` command and an MCP tool.

## Notifications

**One inbox, on mek's server.** Everything that may need the operator lands there, and every device
reads the same one: web, desktop, mobile, the command line. Read and done are kept on the server, so
acting on an item anywhere clears it everywhere.

**Few interruptions.** The inbox holds everything; a notification goes out only for an item that is
important and that the person can act on now:

- a decision only they can make (an approval, a disputed blocking finding);
- something they own broke and is not being handled (main red with no fix under way);
- money about to reach a limit.

Each says what happened, what to do, and opens straight to it. Anything else waits in the inbox. A
notification that turned out to need nothing is a bug in this rule.

**Routing with tot.** tot's decision models sort each item: how important it is, whether it can be
acted on now, who should get it (the person, a teammate, or their agent), which items are one event
seen twice, and which to group. Rules come first and a model can't override them: the three kinds above
always reach their person, and a stranger's words never reach an agent. Where a model is unsure, the
item goes to the inbox without a notification. Every routed item says why it was routed ("notified:
you approve changes to `deploy.yml`"), and the person can answer "didn't need me" or "should have told
me"; those answers are how the models are judged and improved.

**Attention is the budget** (owner, 2026-12-17). A list the operator can't finish is not
actionable, so no surface shows raw activity by default. mek folds activity into a few decisions:

- **Decisions, not events.** The inbox shows what needs the person, each a decision with its action
  ("approve 3 hunks of billing/ in ledger #412"), at most about seven at once. What agents handled,
  what merged and what is delegated folds into one summary line each ("14 merged, 2 red and being
  fixed") that opens on demand.
- **What unblocks most comes first** (owner, 2026-12-18). Decisions rank by what answering them
  unblocks: agents waiting first, since an agent stops until you answer, then the merges it holds,
  then people (`mek_ux::inbox`). Each row says so ("unblocks 1 agent and 2 merges"). New decisions
  show above the ranked ones until their records carry what they unblock; `mek inbox list` gains the
  same field when it is served.
- **Fold by cause.** Items with one cause are one item: forty red runs after one bad merge are "main
  red after #411, 40 runs, agent fixing". The same goes for a CVE across twenty repositories, a burst
  of flaky failures, or a stack of changes.
- **Budget per person.** tot learns how much each person acts on in a sitting and what they act on
  first, ranks by consequence of waiting, and holds the rest until the budget allows. An item that
  waited past its deadline rises; an item that resolved itself disappears without being shown.
- **The same everywhere.** Every list in mek (checks, issues, alerts, the queue, search results)
  starts folded to what needs action, with the count of what it folded and why. Raw activity is one
  step away, never the default.
- **Sparse by default** (owner, 2026-12-17). Each screen answers one question first: a headline,
  the decisions or the main content, and one primary action. A row is a short title and at most one
  short detail; reasons, facts, paths, counts and times are one tap in. Statuses are an icon and a
  color unless the word adds meaning. Nothing is removed from the product, only moved a step in.
  A list shows one to three items before it folds.
- **One question, then choices** (owner, 2026-12-17). A screen asks exactly one question in one
  sentence ("Approve 3 billing hunks in #412?"). Deciding opens 2 to 4 choice cards: a title of a few
  words, one sentence on what follows, and a link to the evidence for that path with the cited part
  highlighted and a deeper explanation. tot checks that the choices are distinct and that each one
  changes the outcome. Everything else is reached by going deeper, not shown beside the question.
- **Room means expanded.** When the screen has room, the top-level items are shown in full, as plain
  content with nothing that looks like a toggle. A fold appears only for what does not fit.
- **Responsive to the space it has.** A phone gets the question alone, choices in a sheet and detail
  as a full-screen step. A tablet adds a side sheet for detail. A desktop shows the choices inline and
  a detail pane beside the question that previews the evidence for whatever is focused. Text and
  fields keep a readable width; extra width becomes the detail pane or margin, never a stretched row.
- **Details at the bottom of a drill-down.** Cost, durations, counts, proofs and times are not on
  every row at every level. Each level shows what decides the next step; the lowest level (a job, a
  step, a charge) shows every fact. Trends are sparklines, with the exact value on hover or press.
- **Live.** Every surface renders from one model fed by a stream of status records, so it changes
  as things happen, without a reload. A new item that ranks into the first three arrives in place;
  anything else raises its fold's count. Nothing moves under the person's pointer or focus: new
  items wait behind "3 new" until they look away.
- **Click to open.** Anything that leads somewhere opens when it is clicked, tapped or entered: a
  row, a card, a fold, a breadcrumb, a sparkline. There is no Open or View button, and no
  select-then-press. Buttons are only for acts that change something.
- **Instant, except for joy.** Every change of screen, panel, fold or row is drawn in full on the
  next frame, with no transition. Animation is kept for a few moments of happiness (a change
  landed, main green again, the inbox at zero, a raise approved), is brief, never blocks input, and
  is off with reduced motion.
- **Code reads as code, times as chips** (owner, 2026-12-18). Paths, files, directories, commit
  messages and shas are always set in the monospaced font, inside a sentence too. How long ago
  something happened is a small chip ("12 min ago"); hovering or focusing it shows the whole
  moment, to the second, on the viewer's clock and with its offset from UTC.
- **Self-explanatory by discovery.** Concepts explain themselves through use, not copy: a fold opens
  in place to show what it folded; an icon or mark says what it means on hover, long-press or focus;
  an action shows its consequence before it acts; an empty state is one line and a next step; a
  first-use hint appears once per concept and stays dismissed; the command palette finds concepts
  as well as actions.
- **Judged by use.** An item shown and never acted on, or acted on only after it was unfolded, counts
  against the fold. "Didn't need me" and "should have told me" train it, as for routing.

**One model of activity: the Program Status Protocol** (owner, 2026-12-17). mek adopts the
Program Status Protocol (OSC 7501, revision 0.4), a terminal escape sequence for a program's state, as its model of activity, so a job in mek, an agent in a terminal and an item in the
inbox share one vocabulary:

- **A record per thing, at a path.** Each record has an `id` path (`ledger/412/ci/test`,
  `ledger/412/review`), an `app` (`mek`, `claude-code`, `cargo`), a `state`, and optionally `kind`,
  `progress`, `title` and `msg`. Each report replaces its record whole, and clearing a path clears
  everything beneath it. The path is the fold: forty red jobs under `ledger/main` are one record with
  children.
- **Five states, the same everywhere:** `idle`, `working` (with `progress`), `blocked` (needs a
  person), `done` (finished and not yet seen) and `error` (failed and stopped). `blocked` carries a
  `kind`: `permission` (approve something), `question` (answer something) or `auth` (sign in or
  supply a credential). The inbox's "needs you" is exactly the `blocked` records that route to the
  person; `done` and `error` stay until they are seen.
- **State, not events.** Like the protocol, mek keeps the current picture and leaves presentation to
  each client. A notification is a client's reaction to a change of state, rate-limited, never the
  record itself. Read and done are the record leaving `done` or `error`, on the server, so every
  device agrees.
- **Both directions with terminals.** `mek` in a terminal reports its own work as OSC 7501
  (`mek run` and `mek pr checks --watch` show progress, `blocked` and `done` in the terminal's tabs). An
  operator's coding agents that report OSC 7501 in their terminal reach mek's inbox through the local daemon,
  which reads the terminal's status records, so an agent waiting on permission on
  a laptop is one inbox item beside mek's own.
- **The protocol's safety rules hold in mek's surfaces:** text is plain, never markup; control
  characters, bidi overrides and invisible characters are refused or disarmed; each record shows
  where it came from; its limits (`msg` 2048 bytes, `title` 192, 8 levels of path) apply.

**Channels.** Desktop and browser notifications. Optionally email, Slack, Discord and Microsoft Teams,
chosen per person; the inbox stays the source and a channel only carries the item to it.

**Delegated to an agent.** An operator can hand a kind of item to their agent through an integration
(Hive, for example). The agent gets it through mek's API, acts under its grant, and its action is
recorded as "agent X, for user Y, under grant Z". The operator sees what was handed off and what the
agent did, shown as agent text, and can take any item back. mek runs no agent itself; it only delivers.
Items carrying a stranger's words never go to an agent.

## Review

The operator reads few changes: agents and tests review, and the operator steps in where policy says
a person must, or where they choose to (security, networking, billing). GitHub makes the author pick
the unit of review; in mek the **reviewer** picks it.

**Approvals attach to content.** An approval covers hunks, symbols, files, a change request or several,
named by content hash. It survives a rebase that leaves that content alone and goes stale when the
content changes. A change merges when all its content is covered, by people, agents or tests, as the
repository's rules allow for each part.

**Zoom.** One review view, at any scope: a hunk, a symbol, a file, a component, a change request, a
stack as one net diff, a whole area. Lenses regroup the same content: by change request, by component,
by concern (everything touching billing across all open work), since I last looked, after merge.
Mechanical changes (renames, moves, formatting, generated files) fold into one verified line, so a
change of thousands of lines shows the few that matter. Each changed line shows the tests that run it.

**Landing part of a change.** Approving part of a change can land that part: mek builds it on main,
runs the pipeline and merges it if green, and the rest stays open. A repository can instead say that a
partial approval only counts toward the whole, and who must approve the rest.

**Policy first, then tot.** Deterministic rules, never a model, recognize high-risk code: billing,
security, personal data, legal liability, network routing, and whatever else a repository adds. A match
skips every model and requires people: one, or more where the rule says. Each match names its rule.
Only content no rule matched goes to tot, which decides, from evals of past and present reviews,
whether agents' reviews and tests are enough. tot is pushed as far as it goes before anything larger
is considered.

**tot's bar.** tot runs in shadow mode first: it recommends, while agents and people still decide, and
the gap between them is measured. Its decision counts only once, on changes it has not seen, it agrees
with upheld human decisions at least as often as an agent reviewer does, and has missed nothing that
later broke main. Labels come from the repository's history: findings upheld or dismissed, reverts,
merges that broke main, and the owner's own decisions.

**What policy matches.** Rules match four signals: paths, dependencies (a payments SDK, auth and
crypto crates), config files (hosting, routing), and type markers such as a personal-data wrapper,
followed into any code that touches the value. Types survive moves and refactors; paths are the quick
start. The repository's policy names who approves changes to the policy itself; where it says nothing,
the tenant admin's setting decides.

**Solo developers.** A rule cannot require more people than the repository has who can approve: mek
refuses that rule and says why. On a solo repository, the developer's own approval, made with their
credential, is the human approval.

**When approved content changes.** An approval stays on every hunk whose content is unchanged, so a
clean rebase keeps all of it. Only changed hunks need review again, shown as "since your last look".

**Landing a part.** mek builds main plus only the approved part and runs the full pipeline on it. If the
part does not build or pass alone, mek names the unapproved hunks it depends on.

### The review screen

- **First, what needs you.** Opening a change shows only what is the reviewer's to decide: policy
  matches waiting on them, unresolved blocking findings, changed lines nothing covers. Covered content
  is folded; the diff is one step in.
- **Findings look like what they are.** Agent and review-service findings have their own style and name
  their source (which agent, under whose grant). The same finding from several sources is one finding
  listing all of them. Human comments look like comments.
- **Zoom by breadcrumb and keyboard.** A breadcrumb shows the scope (stack › change › component ›
  file); keys zoom in and out and switch lenses. Approve applies to exactly the scope shown. Web and
  desktop behave the same.
- **Tests in the gutter.** Each line is marked covered, covered with mutants killed, or uncovered; a
  hover or key lists the tests that ran it and their results.
- **Presence without noise.** Reviewers see who has which scope open and who claimed which part, and
  can follow a partner's view to pair. No live cursors.
- **Mechanical changes fold only when verified.** A rename, format or regenerated file folds to one
  line only if mek re-derives it exactly; anything it can't reproduce stays open.

## CI

- **Verdict and why, first.** A change's CI opens on one line: passed, failed or running, and why
  ("3 jobs reused from abc123, 2 ran, lint failed"). Below it only failing and running jobs; passed and
  reused ones fold into a count.
- **Reuse shows its proof.** A reused job names the run and commit it came from and, expanded, the input
  hashes that matched.
- **Failures come with their cause.** The failing lines (test, assertion, compiler error) sit at the top,
  with the changed lines they point to and whether the same job fails on main. The full log is one step
  away.
- **A change's failure says whose it is.** A change's Checks ask first whether what fails is this
  change's fault: a job that fails the same way on main is main's, and the page names the change that
  fixes it and offers to wait for it; one that fails only here is the change's own.
- **Flaky is named, never hidden.** A test is called flaky only with evidence: it passed and failed on
  the same inputs. A flaky failure stays red with that evidence beside it; mek never retries it to
  green. Each repository has a list of flaky tests with owners.
- **Across a repository: main, then the queue.** Is main green; if red, which merge broke it and who is
  on it. Then running and waiting jobs, machines in use against the plan's limit, and this month's spend.
  Trends in duration, reuse and flakes are one step away.
- **Cost on every job.** Each job shows its machine time and price; each change shows its total, what
  reuse saved, and what the same run would cost on GitHub's runners.
- **The pipeline has its own page,** rendered from `mek/pull-request.js`: jobs, dependencies and each
  job's inputs, and for a given change which jobs were skipped and why. The graph lives there, not on
  every run.

## Billing

- **A base plan plus metered use,** through Stripe. The plan sets concurrency and support; machine
  time, storage and egress are metered at mek's cost times the markup.
- **At the limit, work waits.** New jobs queue until the limit is raised or the month resets; running
  jobs finish. Nothing is billed past the limit. Billing admins are told at 80% and at the limit.
- **Raising it.** A billing admin raises the limit from the notification, the CLI or the app, and queued
  jobs start at once. An agent may request a raise, which reaches a billing admin's inbox; it can never
  raise it itself.
- **Billing opens on whether the month fits its limit** (owner, 2026-12-18, from the organization
  pages canvas): with a request to raise the limit open, the one question carries the forecast
  ("With about $21.40 of $25 forecast, raise the limit to $40?"); then the spend so far and the
  forecast against the limit, colored by where the month lands, and the agent's request with what
  the month would come to if granted. Then where the money went by
  repository (each opens the repository), the bill by unit, the agent grants, and what GitHub would
  have charged (`mek_ux::spend`).
- **Cost and markup shown per unit.** Each unit shows what mek pays for it and the markup on top.
- **Limits below the tenant.** A repository and an agent's grant can each have their own limit, and
  queue at it like the tenant does, so one runaway agent can't spend the month.
- **Free tier.** Public repositories only, at most 10 per account, on Fly's smallest machine with
  concurrency 1 and the lowest queue priority. mek's operators can raise these for an account. Forks
  still never get a machine.

## Security

- **Three kinds of alert:** vulnerable dependencies (advisories matched against the lockfile), secrets
  erk finds in pushes or logs, and policy drift (a high-risk rule removed, a workflow gaining a secret).
  Static analysis comes later, through integrations.
- **Few interrupt.** A leaked secret always does. A vulnerability does when mek can show it is reachable
  (the vulnerable function is called), or when the advisory names no function and is high or critical.
  Everything else waits in the security list, grouped by the fix that clears it.
- **Fixes go through review.** An alert can be delegated to the operator's agent, which opens a fix
  change; mek never runs the agent. The fix is reviewed like any change, and policy still requires a
  person where it matches.
- **Private reports.** A repository can turn on a private report form, with its `SECURITY.md` shown
  first. A report opens a private advisory only the reporter and maintainers see. The reporter is a
  stranger: their words are shown as untrusted and never sent to an agent.
- **Fixes under embargo.** An advisory has a private fork whose changes run CI on mek's machines, with
  results only its members see and nothing in public checks. Publishing merges the fix, posts the
  advisory and requests an identifier.
- **A secret is never stored or shown.** A push containing one is refused before it is stored, naming
  the file and line but not the value. In a CI log the value is scrubbed before it is saved, and the
  owner is told to rotate it.

## Change requests

- **A change is a commit with a stable ID.** Each commit carries a change ID trailer; amending or
  rebasing it makes a new patchset of the same change. A branch of several commits is a stack.
- **Stacks land bottom-up.** A change lands once it is approved and green and everything below it has
  landed or is landing; the rest of the stack rebases on its own. A reviewer can approve a stack's net
  diff at once.
- **Every landing goes through the merge queue:** tested on main plus whatever is ahead, batched when
  busy, bisected when a batch fails. Main cannot go red from two merges racing.
- **A change's page leads with its state and what is left** ("needs Ana on billing/, lint red"). Then
  the description, the stack around it, and review, CI and history.
- **The description is the author's, labeled as theirs.** Below it, in a distinct style, mek adds what
  it computed: components touched, policy matches, tests added, provenance. Claims and facts never look
  alike.
- **Repositories lead with what is wrong** (owner, 2026-12-18). A red main comes first, saying who
  is on it ("ledger's main is red; waaagh-ops is on it"), then the repositories where something
  waits on you or agents work, each in one line of words with main's last runs beside it; the quiet
  ones come last. Its rules show in words; setting names are on Settings (`mek_ux::repo::Health`).
- **Changes group by what they wait on** (owner, 2026-12-18). The Changes list opens on what waits on
  you, then on checks, then on agents, then what is ready to land; landed ones fold. What a change
  waits on is this list's question, so here each row says why in one line ("4 of 9 checks running, 5
  reused") rather than a tap in. Where the open ones don't fit, each group past what waits on you
  shows one and folds the rest. `mek pr list` names the same group (`mek_ux::change::Waits`).
- **Search answers first** (owner, 2026-12-18). A search for a symbol opens on where it is defined,
  what it does and what tests run it; then where it is used, then the open changes that touch it;
  public code stays folded. The command palette (Ctrl K) finds changes, code and repositories by name
  beside its commands, each row naming the `mek` command that shows what it opens.
- **Agents say what they are doing** (owner, 2026-12-18). The Agents list opens on the agents that
  wait on you, each saying what it is doing and on what it waits, then those waiting on someone or
  something else, then those at work with their change and last action; idle ones last. A grant reads
  as a sentence ("May push and open changes in ledger.") with what it spent this month against its
  limit, as Billing shows it (`mek_ux::agent`).
- **Insights say what changed and why** (owner, 2026-12-18, from the organization pages canvas).
  Each trend is a sentence of how it moved since last week ("Flaky runs fell from 6 to 1."), with
  its cause where mek knows it and it is about where you are. What got worse comes first, then what
  got better; trends that moved less than a tenth (two points, for a percentage) say they held and
  come last. Its week is the one Checks shows (`mek_ux::insight`).
- **People says who can do what** (owner, 2026-12-18, from the organization pages canvas). People
  lists people and agents together, most able first: those who change rules and merge, those who push
  and open changes, agents that only alert and ask, then those who only comment and read. Each row
  says what its role or grant allows, in words, and where; an agent's detail names its grant, whose
  it is and what it spent, and opens what it is doing (`mek_ux::access`).
- **The org shows what each level sets** (owner, 2026-12-18, from the organization pages canvas). An org's
  Overview opens on what needs you there: a leaked secret first, then the inbox's decisions in its order.
  Below them the org as a tree: the org,
  each directory and each repository, each tagged with what it sets in words ("2 people review",
  "lint, test-e2e must pass") and each repository with main's health. Everything under a level
  inherits what it sets (`mek_ux::rules`).
- **A directory says what it sets and what it inherits** (owner, 2026-12-18, from the organization
  pages canvas). A directory's Overview asks one thing: main's health and the first rule it sets
  ("ledger's main is red; here 2 people review."). Then its repositories with main's health, what
  it sets itself with what that replaces ("northwind: 1 person reviews"), and what it inherits from
  above with where it comes from. Each rule opens the settings where it is set (`mek_ux::rules`).
- **Stale changes are surfaced, never closed for you.** After a repository's idle time, a change shows
  as stale to its owner, or the operator of the agent that wrote it, with why it is stuck. Owners can
  close in bulk.

## Issues

- **For operators and their agents.** An issue is a work item with structured fields (acceptance
  checks, blocked-by, area) that the CLI and MCP read as cleanly as people do. Outside reports arrive
  as untrusted until a maintainer accepts them.
- **Two ways to close,** chosen per repository and overridable per issue: closed when the change that
  names it lands, or closed only when its acceptance checks pass on main. By default an issue that
  names checks closes when they pass, and one without closes on landing.
- **Structure:** sub-issues, blocked-by (across a tenant's repositories too), labels and milestones.
  The default view is "ready": open, unblocked and unclaimed.
- **Claims expire.** An agent claims an issue under its grant; the claim shows who is on it and lapses
  after a set time with no pushes or updates, returning the issue to ready.
- **Import from GitHub once,** with comments, labels, milestones, sub-issues and blocked-by, and links
  back. GitHub's issues and pull requests are `gh-12` in mek; mek's own issues and CRs have normal numbers,
  from one sequence.
  Two-way sync is a very low priority, and nothing waits for it. How issues are stored: [docs/issues.md](docs/issues.md).

## Browsing and discovering code

- **A repository opens on its state, then its code:** main's health and what needs you here, then the
  file tree and README. A visitor who can't see that state gets the tree and README.
- **Precise navigation.** Go-to-definition and references come from an index built as a pipeline job
  and reused like any other, so they are exact for the commit on screen. Where there is no index, text
  search stands in and says so.
- **Overlays are on by default:** coverage from main's latest run, blame with provenance (proven agent
  or unaccounted), owners and the policy rules that match the file, and open changes that touch it.
  Each can be turned off.
- **Search covers every repository you can read,** on main by default and any ref on request. tot
  decides when to widen a search to public code, and also runs a small public search alongside in
  case it finds something relevant; public results are labeled apart from yours.
- **Discovery is an experiment.** Your repositories first, ordered by what needs you; public ones by
  search; an explore page with trending and topics; and tot's suggestions of related repositories. All
  are built and measured before any is chosen.
- **GitHub repositories are browsable too,** from mek's mirror of each installed repository. A private
  one is shown only to people GitHub says can read it.

## Managing repositories

- **Organization, directory, repository** (owner, 2026-12-17). Repositories belong to an
  organization and, if it wants, to directories, which can nest. Directories are for keeping things
  organized and for rules that hold across repositories: a directory's settings (review policy,
  limits, required checks) apply to every repository under it, and each value shows whether it comes
  from the organization, a directory or the repository. No one has to use directories, and someone
  whose organization does can still choose not to see them and move between repositories by search.
- **Settings live on mek's server,** edited in the app, the CLI or the API, and every change is in an
  audit log with who made it. `mek.toml` goes away. `Mek-*` commit trailers stay as they are: a change
  can set what each setting's scope allows it to, and a fork's trailers are dropped. Each value shows
  where it came from.
- **Access:** fixed roles for people (read, write, maintain, admin, billing) at tenant or repository
  level, and agent grants scoped to repositories and actions, all checked by Cedar. For any person or
  agent, the access page shows exactly what they can do and which grant allows it.
- **Getting started is installing the App.** mek then runs the repository's pipeline, or one suggested
  from its `ci.yml`, on main straight away and shows the verdict, how long it took, and what it cost
  beside GitHub. No configuration needs writing first.
- **Removal is never instant.** A removed repository is archived read-only for 30 days, with a full
  export of its runs, reviews, issues and provenance. Restoring it in that time brings everything back;
  after that mek purges its data and says so.

**Together.** Reviewers split a change by scope, each approving their part; two can review the same
part together; one can hand the rest of a review to someone else, who sees what is covered and what
is left.

**Sources.** A review can come from the author, their own agents through mek's API, a review service
(CodeRabbit, GitHub's Copilot review, others), or a teammate. All of them land as findings in one
shape, and a blocking finding is red whichever source it came from.

**Self-review tools,** computed by mek and tot, no LLM:

- a brief of the change: files ranked by risk, public API changed, dependencies and `Cargo.lock`
  changed, workflows and settings changed, changed lines that no test ran, tests added or removed;
- the repository's own checklist (in its settings), ticked by the reviewer and kept with the change;
- optionally, a wait before the author may approve their own change, for fresh eyes. Off by default.

**Honest about who reviewed.** mek records the credential that acted: the author, agent X under
grant Z, or a review service. When a change's only review came from the credential that pushed it,
the verdict says so. It doesn't block; a solo repository's settings decide whether it may merge.

## Later personas

Named so that today's choices don't close them off; not designed for yet.

- **The agent.** Uses the MCP server and API: stable shapes, errors that say what to do next.
- **The reviewer.** A teammate reading changes agents wrote: who pushed it under which grant, which
  lines mek can prove an agent wrote and which are unaccounted, the conversation behind it, the
  review's findings. Mode: Read.
- **The outside contributor.** Comes from a fork and gets no machine; every deferred check says why and
  how trust is earned.
- **The tenant admin.** Budget, grants, settings and their sources, the audit trail. Mode: Operate.
- **The evaluator.** Deciding whether to leave GitHub Actions: mek's agreement with their `ci.yml` and
  what reuse saved, from their own repositories. Mode: Persuade.
- **The operator of mek.** Quotas, abuse, legal; separate from project powers, every action logged in
  public.

## Commitments

- Every answer explains itself in one sentence, with a link to the evidence.
- Agent text looks different from human text, everywhere.
- mek shows what it can verify, such as the credential that pushed or reviewed. What a client only
  reports is labeled as reported, never shown as fact.
- Money never surprises: the limit is shown before it is reached, and what happens at it. Every charge
  traces to the work that caused it.
- The price is honest: linear in what is used, with one markup over mek's own cost, lower than
  GitHub's ([docs/platform.md](docs/platform.md#mek)).
- Plain words. No marketing language, no exclamation marks, no filler states.
- Nothing internal is shown on a public page.
