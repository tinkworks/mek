# GitHub-compatible API

mek plans to let `gh` (through `GH_HOST`) and waaagh's scripts point at a mek instance and work
unchanged. This is the subset of GitHub's REST and GraphQL API those scripts use (#101).

**A commit's checks are served**, from mek's own runs: [Checks and statuses](#checks-and-statuses). **A
repository, its pull requests, commits, branches, trees and files are served** to a person, read from GitHub:
[Repository reads](#repository-reads). Nothing is written and there is no issue store (#52): every other row
below is **not served**, with the one thing that would make it served.

An unserved API shape answers **501 Not Implemented** with the standard error envelope
(`{"error": {"code": "not_implemented", "message": "..."}}`): any path starting with `/repos/`, and
exactly `/graphql`, `/user` and `/rate_limit`. Every other unknown path is a **404**; `/repos` with
no trailing slash does not match and stays 404.

## Who may read

A served route needs a token from `MEK_API_TOKENS` ([settings.md](settings.md)), sent as `gh` sends
one (`Authorization: token TOKEN`) or as `Bearer TOKEN`. The token is checked first. Errors are
GitHub's body, `{"message": "..."}`:

| Request | Answer |
| --- | --- |
| no token, or one that isn't in `MEK_API_TOKENS` | 401 |
| a token of another tenant | 404, as GitHub hides a repository from whoever may not read it |
| an agent's token without `checks:read` (`settings:read` and `settings:write` name settings, not checks) | 403 |
| an agent's token with `checks:read`, for a repository of its tenant | the answer |
| an agent's token, for a [repository read](#repository-reads): no grant names them | 403 |
| a person's token with any role in the tenant | the answer |

`checks:read` is a grant of its own, read-only and off unless the token's entry in `MEK_API_TOKENS`
names it when the token is made: `agent:scout@alice acme checks:read <token>`, or beside a settings
grant, `settings:read+checks:read` ([settings.md](settings.md#who-may-change-them)). It reads nothing
else, changes nothing, and no other grant implies it, so a token made before it existed sees nothing
new. A refusal doesn't depend on what exists: the 403 of a token without the grant is the same body for
a repository or commit that has checks and one that doesn't, and a token of another tenant gets the
same 404 for every repository. The boot log counts the agent tokens that hold it, never their names.

Without `MEK_API_TOKENS`, or without a run store (`DATABASE_URL`), the routes stay 501 as above. The
design's "only the owner can read it" ([design.md](design.md#the-interface)) is kept by the tokens:
a stranger has none.

## Repository reads

The rows marked "GitHub" below are asked of GitHub with the App's read-only token and answered in its shape.
They need the GitHub App beside what the checks need; without it they stay 501.

- **Who.** A person's token with any role in the tenant, as GitHub's `read` role reads code. An agent's token is
  a 403, whatever its grants, and so is a person's token sent with `x-mek-acting-as: agent`. Only the
  repositories in `MEK_GITHUB_REPOSITORIES` are read, spelled as there; any other is the 404 of one that doesn't
  exist. A refused request never reaches GitHub.
- **Fields.** Only the fields named in `crates/mek-github/src/pulls/as_github.rs` are passed on. Left out: every
  credential (a private repository's `temp_clone_token`, the token in a file's `download_url`), the
  `email` of a commit's author and committer, the App's own `permissions`, and the URLs of GitHub's API. Text is
  passed on as it is: a commit's message (its `Co-authored-by` lines too), a patch or a file may hold an email
  address. A review still being written is left out.
- **Parameters** are GitHub's; one the endpoint doesn't have is ignored. `per_page` and `page` page the lists,
  and a full page carries a `Link` header to the next (no `prev`, `first` or `last`), so `gh api --paginate`
  reads them all; the last page may be empty.
- **Media types.** JSON, and for a file's contents `application/vnd.github.raw`, up to 1 MB. `.diff`, `.patch`
  and the others are a 501.
- **Budget.** Each read is a call to GitHub, free when nothing changed (its `ETag`), but for one pull request,
  which is always read anew so that GitHub works out its merge. Below the hourly budget kept
  for checks the answer is a 503 with `Retry-After`. At most 4 reads run at once. An answer over 8 MiB is a 422.
- `gh` with `GH_HOST` asks an Enterprise host under `/api/v3/`, which mek doesn't serve: use the base URL.

## Pull requests

| Endpoint or command | Status | What would make it served |
| --- | --- | --- |
| `gh pr list` | not served | a pull-request store fed by a mirror (#51) |
| `gh pr view` | not served | a pull-request store with files, labels and checks |
| `gh pr create` | not served | a pull-request write path onto the mirror |
| `gh pr edit` | not served | a pull-request write path onto the mirror |
| `gh pr ready` | not served | a draft-state field and write path in the store |
| `gh pr merge` | not served | a merge path with GitHub or local git |
| `gh pr review` | not served | a review store and write path |
| `gh pr comment` | not served | a comment store and write path |
| `gh pr update-branch` | not served | a branch update path on the mirror |
| `GET repos/{r}/pulls` | served: GitHub | - |
| `GET repos/{r}/pulls/{n}` | served: GitHub | - |
| `GET repos/{r}/pulls/{n}/files` | served: GitHub | - |
| `GET repos/{r}/pulls/{n}/commits` | partial: GitHub, without the `email` of author and committer | - |
| `GET repos/{r}/pulls/{n}/reviews` | served: GitHub | - |
| `GET repos/{r}/pulls/{n}/comments` | served: GitHub | - |
| `POST repos/{r}/pulls/{n}/comments/{id}/replies` | not served | a review-comment store and write path |
| `PUT repos/{r}/pulls/{n}/merge` | not served | a merge path with GitHub or local git |
| `POST repos/{r}/pulls/{n}/update-branch` | not served | a branch update path on the mirror |
| `GET repos/{r}/commits/{sha}/pulls` | served: GitHub | - |

## Issues

| Endpoint or command | Status | What would make it served |
| --- | --- | --- |
| `gh issue list` | not served; `mek issue list` is | a GitHub-shaped issue store (#52) |
| `gh issue view` | not served; `mek issue view` is | a GitHub-shaped issue store (#52) |
| `gh issue create` | not served | a GitHub-shaped issue store (#52) |
| `gh issue edit` | not served | a GitHub-shaped issue store (#52) |
| `gh issue comment` | not served | a GitHub-shaped issue store (#52) |
| `gh issue close` | not served | a GitHub-shaped issue store (#52) |
| `gh label list` | not served | a label store beside the issues (#52) |
| `gh label create` | not served | a label store beside the issues (#52) |
| `GET repos/{r}/issues` | not served | a GitHub-shaped issue store (#52) |
| `GET repos/{r}/issues/{n}` | not served | a GitHub-shaped issue store (#52) |
| `GET repos/{r}/issues/{n}/comments` | not served | an issue-comment store (#52) |
| `GET repos/{r}/issues/{n}/labels` | not served | a label store beside the issues (#52) |
| `GET repos/{r}/issues/{n}/labels/{name}` | not served | a label store beside the issues (#52) |
| `GET repos/{r}/issues/{n}/timeline` | not served | an issue event history (#52) |
| `GET repos/{r}/issues/{n}/events` | not served | an issue event history (#52) |
| `GET repos/{r}/labels` | not served | a label store beside the issues (#52) |

## Checks and statuses

| Endpoint or command | Status | What would make it served |
| --- | --- | --- |
| `GET repos/{r}/commits/{sha}/check-runs` | partial: `app_id` answers 501 | `app_id` (mek's checks all come from one app) |
| `GET repos/{r}/commits/{sha}/status` | served: mek's checks | - |
| `GET repos/{r}/commits/{sha}/statuses` | not served | mek's own status results served over HTTP |
| `GET repos/{r}/branches/{b}` | served: GitHub, without `protection_url` | - |
| `GET repos/{r}/branches/{b}/protection` | not served | branch-protection rules stored and served |
| `GET repos/{r}/branches/{b}/protection/required_status_checks` | not served | branch-protection rules stored and served |
| `GET repos/{r}/rulesets` | not served | repository rulesets stored and served |
| `GET repos/{r}/rules/branches/{b}` | not served | repository rulesets evaluated for a branch |
| `GET repos/{r}/compare/{a}...{b}` | partial: GitHub, one repository's refs, without the `email` of author and committer | a fork's `owner:branch` |

The two served routes read the runs whose checks go on the commit (at most 20, newest first) and
answer `mek`, the run's verdict, as on GitHub, then `mek / FUNCTION` for each job, each run's newest
first. On GitHub the jobs are only rows in the `mek` check's summary (one check per commit, owner,
2026-12-19); here each is a check of its own.

- `{sha}` is a full commit id. These two look no branch or tag up, so a branch, tag or short id is a
  404, and so is a commit without a run, as GitHub answers for a commit it doesn't know.
- **check-runs** answers `total_count` and `check_runs`, each with `id`, `name`, `head_sha`, `status`
  (`in_progress` or `completed`), `conclusion` (`success`, `neutral`, `failure`, or `null` while it
  runs), `started_at`, `completed_at`, `details_url` (`null` here; the check on GitHub links to its run in the app),
  `external_id`, `output.title`, `output.summary`, `app.slug` (`mek`) and `pull_requests` (empty).
  `filter=latest`, the default, keeps the newest check of each name, `filter=all` every one;
  `check_name` and `status` filter as on GitHub. `app_id` is a 501 naming it, not ignored: it would
  answer other checks than asked for. A `filter` of any other value is a 422.
- **status** answers `state`, `sha`, `total_count` and `statuses`: the newest check of each name as a
  status (`context` its name, `description` its title, `state` `success` for a passed or neutral check,
  `failure` or `pending`). `state` is `failure` if one failed, else `pending` if one runs, else
  `success`. mek posts checks, not statuses, so `GET .../statuses` stays unserved.
- `per_page` (default 30, at most 100) and `page` (from 1) page both lists, as on GitHub; other values
  are ignored, as GitHub ignores them. A page with more after it has a `Link` header to the next, which
  `gh api --paginate` follows.
- A check's `id` is unique among mek's checks but is not GitHub's: twice the job's number, or twice
  the run's plus one for its verdict.

## Runs

| Endpoint or command | Status | What would make it served |
| --- | --- | --- |
| `gh run list` | not served | mek's runs exposed with GitHub-shaped run ids |
| `gh run view` | not served | mek's runs exposed with jobs and logs |
| `gh run rerun` | not served | a rerun path over mek's runs |
| `gh run cancel` | not served | a cancel path over mek's runs |
| `GET repos/{r}/actions/runs` | not served | mek's runs exposed with GitHub-shaped run ids |
| `GET repos/{r}/actions/runs/{id}` | not served | mek's runs exposed with jobs and logs |
| `GET repos/{r}/actions/jobs/{id}/logs` | not served | mek's job logs served over HTTP |
| `POST repos/{r}/dispatches` | not served | a repository_dispatch path into mek's pipeline trigger |

## Contents and git data

| Endpoint or command | Status | What would make it served |
| --- | --- | --- |
| `GET repos/{r}/contents/{path}` | partial: GitHub, files to 1 MB, without `download_url` | larger files, from the git mirror (#51) |
| `GET repos/{r}/git/matching-refs/tags/` | not served | a git data mirror holding refs (#51) |
| `GET repos/{r}/git/trees/{ref}?recursive=1` | served: GitHub | - |
| `GET repos/{r}/commits/{sha}` | partial: GitHub, without the `email` of author and committer | - |
| `GET repos/{r}` | partial: GitHub, without `permissions` and merge settings | the person's own permissions |
| `gh repo view` | not served | a repository record in the mirror (#51) |

## GraphQL

| Endpoint or command | Status | What would make it served |
| --- | --- | --- |
| `POST /graphql` | not served | a GraphQL schema over the REST stores |
| `gh api graphql` (query `repository`, `viewer`, `pullRequest`) | not served | a GraphQL schema over the REST stores |
| `repository(owner, name)` | not served | a GraphQL schema over the REST stores |
| `pullRequest(number)` with `reviewThreads` | not served | a GraphQL schema over the pull-request and review stores |
| `pullRequest(number)` with `closingIssuesReferences` | not served | a GraphQL schema over pull requests and issues |
| `pullRequest(number)` with `statusCheckRollup` | not served | a GraphQL schema over mek's check results |
| `pullRequest(number)` with `mergeStateStatus` | not served | a GraphQL schema over pull requests and required checks |
| `pullRequest(number)` with `autoMergeRequest` | not served | an auto-merge store and write path |
| mutation `resolveReviewThread` | not served | a review-thread store and write path |
| mutation `enablePullRequestAutoMerge` | not served | an auto-merge store and write path |
| `viewer` | not served | a mek identity or session layer |
| `GET /user` | not served | a mek identity or session layer |
| `GET /rate_limit` | not served | an API rate limiter exposed at that endpoint |
