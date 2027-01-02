# Stacks: check each layer once, land them all at once

A stack is pull requests on each other's branches: the bottom one on the default branch, each next one on the
branch of the one below. The owner's direction (2026-12-19): get every layer green, then land them all at once,
and never run a check again only because the changes are stacked or queued. Anyone can run `mek pr land`, a
person or an agent, and mek decides it the same way every time, from its own verdict and what its tools know.

## What it cost before

The stack of #344 and #346 ran `ci.yml` six times where three would have done (twelve workflow runs, counting
`bazel.yml`):

| Run | Why | Needed |
| --- | --- | --- |
| #344 at its head | its own check | yes |
| #346 at its first head | its own check | yes |
| #346 after "Merge nav-defaults into nav-views" | #344 had merged main in | no: nothing of #346 changed |
| #346 after "Merge main into nav-views" | #344 had landed | no: GitHub had moved it to main, and its green `ci` held |
| main after #344 landed | push to main | once for the stack |
| main after #346 landed | push to main | the same |

The ruleset requires `ci` on the pull request's head and not that the branch is up to date with main, so a
layer that GitHub moves onto main after the one below lands keeps its green check. Restacking only made new
heads, and new heads ran everything again.

## `mek pr stack` and `mek pr land` (built)

- `mek pr stack gh-N` finds N's stack through GitHub. Going down, it follows the branch each pull request is on to
  the one open pull request with that branch, until it reaches the default branch. Going up, it follows the one
  open pull request on the top layer's branch. A fork's branch is never a layer, and neither is a branch that
  two pull requests share. Each layer's checks count with the checks the default branch requires, where it
  lands, even while it is on another branch, which requires none. The checks ran on the layer's own branch: if
  main moved since, what lands is main's newest files with the stack's, as for any pull request whose branch
  needn't be up to date (main's own run shows it). A draft, a conflict or a rule of the branch it is on holds
  the layer too. A layer is also checked to have the layer below's
  head in it (GitHub's compare): if it doesn't, its checks never saw what will land under it.
- `mek pr land gh-N` lands every layer up to N, bottom first, or nothing. First a pure function (`plan` in
  `crates/mek-cli/src/table/land.rs`) decides from the stack and each layer's verdict alone, so the same facts
  always give the same answer. A property test checks that the answer is all or nothing, and the same each
  time. Then each layer is squash-merged with `sha` set to the head that was judged, so a push in between makes
  GitHub merge nothing. The next layer is moved onto the default branch, and the same happens to it. Nothing is
  pushed, so no check runs again. GitHub answers 405 for a moment after a move; mek asks again, up to five
  times, three seconds apart.
- The default branch's rules count for a layer only once it is there, and GitHub's merge lets a person who may bypass
  them through. So the approvals its rulesets require are counted for the upper layers before anything lands. And just
  before each merge mek reads the pull request again where it is now: it lands only if GitHub says it may be merged.
  A rule mek can't judge beforehand (code owners, resolved threads, the older branch protection) stops the landing
  there, with the layers below it landed.
- The verdict is `pr checks`' verdict: every check on the head passed, nothing still runs, and every required
  check is there. Where mek's App posts its `mek` check, that check is part of the verdict, and so is
  everything mek's verdict already holds (below).

Working rule, for people and agents: don't merge the layer below, or main, into a stacked branch unless GitHub
reports a conflict. Land with `mek pr land`.

## What mek's verdict draws on

The verdict a layer lands on is one answer for its files, made from facts mek can show:

- **Its own jobs, reused by inputs** (`crates/mek-runs`): a job whose inputs are the same as an earlier passed
  job's takes that answer without a machine.
- **reseetz**: a job run on the owner's machine, signed with the reseetz key, counts for the platform-neutral
  functions when the repository's `trust` is `local` (#321, #323).
- **grotz**: Bazel actions that main or the owner's machine already ran are hits in grotz's action cache, so a
  build or test job that has to run does only what changed.
- **tot**: its classifiers give mek a score with features and a threshold, never a retry. A test named flaky
  is shown with its evidence, and stays red.
- **Internal checks** with no machine: `plan`, `lockRules`, `repoRules`, `provenance`.

## Judging and sharing in a stack (built)

- **Every layer is judged where it is.** A pull request whose branch is on the branch of the repository's one open
  pull request from it, and so on down to the default branch, gets mek's check before it is moved: on GitHub's
  merge of it into the layer below, which is the files of the stack up to it. The question is the one every
  check of mek's answers, whether it may land on the default branch. A fork's pull request is never a layer.
- **Answers go up a stack.** A machine's answer from a pull request is that pull request's alone
  ([design.md](design.md#who-may-write-the-cache)), because a dependency can leave a file that a later job uses.
  The layer directly above runs all of that code anyway, when GitHub's merge is onto the layer below's newest
  commit: so its jobs take a machine's answer from a run of that commit with the same inputs
  (`mek_runs::Below`). Only from the layer directly below, and only from runs of its newest commit.

## The app (built)

A pull request's Stack (`/app/<owner>/<repo>/pulls/<number>/stack`) lists each layer, the top one first, with its
verdict, what holds it and how many of its jobs were reused. Then it has either the Land button, for a person signed
in to GitHub, or the layers that hold the stack back. Land is asked twice and does what `mek pr land` does, with the
person's own token ([access.md](access.md#acting-as-yourself-on-github)), up to the pull request on screen:

- mek reads and judges the stack again, by the same rules (`crates/mek-github/src/pulls/stack.rs`), and lands nothing
  if a head, a layer or the branch isn't the one the person saw.
- mek answers within 8 seconds. A longer landing goes on, and reading the stack again shows how far it is; one that
  stops then says why only in mek's log and, for what was done, the action log. One landing at a time in a repository.
  A restart of mek cuts one off between two layers.
- The App may not read Actions' runs: a commit's check suites say whether a workflow goes on. A commit whose statuses
  it may not read holds its layer, since one could be red, so there the button stays away until the App has "Commit
  statuses: Read"; `mek pr land` fails there too. Rules of the default branch it may not read are said over the button.

The sample change page (`/app/?sample`) shows a made-up stack.

## Main after a landed stack (built)

The owner decided on 2026-12-19 that main checks a landed stack once, on its top layer's commit. It does
not check each layer, and it does not take the stack's own answers as main's.

- `mek pr land` ends each lower layer's squash message with two trailers: `Mek-Lands-Next: #<next layer>`
  and GitHub's own `skip-checks: true`, which must come last. The message is the pull request's text, as
  GitHub's default squash message is; the title stays GitHub's. The top layer's message is left as GitHub
  makes it.
- GitHub starts no `push` workflow for a commit with `skip-checks: true`
  ([docs](https://docs.github.com/en/actions/managing-workflow-runs-and-deployments/managing-workflow-runs/skipping-workflow-runs)):
  no run, so nothing green or red and nothing to deploy, in any repository, with no change to its workflows.
  The top layer's push runs everything on main's newest files, which hold every layer. So a stack of any
  height costs main one run of each workflow. Before, `ci.yml` ran up to twice, and `bazel.yml` started once
  per layer and cancelled all but the last.
- If a landing stops partway, the layers that landed skipped main's CI for a next layer that never came.
  `pr land`'s note says so; main's next push checks them, and its red-main summary names them among the
  merges since the last green run.
