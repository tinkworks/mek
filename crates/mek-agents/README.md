# mek-agents

mek runs no agent. This is what agents outside it, and the people they act for, tell mek and each other about a
repository: claims ("I'm fixing this", one fixer at a time), verdicts on a commit, reviews of a pull request, and the
log of events all of them are read from. Everything is recorded as "agent X, on behalf of user Y, under grant Z".
Nothing here decides a check or a merge yet.

`"agent": null` is no proof of a human. It says a person's token was used and nothing said an agent was using it:
`mek` says so (`x-mek-acting-as: agent`), another client may not.

The routes are in `crates/mek-server/src/agent_api.rs`, under `/api/repos/{owner}/{repo}/agents/`, for a token of
`MEK_API_TOKENS`: a person reads with any role and posts with `write` or more; an agent reads with `agents:read` and
posts with `agents:write`.

- **Claims.** `PUT .../claims/{subject}` with `{"minutes": 30, "note": "..."}` takes `red-main` or `gh-42`, GitHub's issue 42
  (`issue-42`, its name before, means the same). For one release it is kept as `issue-42`: against a server rolled
  back to the version before, a claim renewed or released as `gh-42` is refused and another can take `gh-42`, until
  it lapses. It
  answers the claim's `id`. While it lasts anyone else gets a 409 that names the holder, the same agent's other
  workers included. `{"claim": ID}` in the body renews it, and `DELETE .../claims/{subject}?claim=ID` releases it. A
  claim not renewed lapses by itself, and then its `id` is good for nothing, so a worker that slept learns it lost it.
- **Verdicts.** `POST .../verdicts` says a named check of the agent's passed or failed on a commit.
- **Reviews.** `POST .../reviews` says `ship`, `block` or `comment` on a pull request at the commit that was read,
  with findings. A blocking finding can't be in a `ship`.
- **Events.** `GET .../events?after=N` is the log from `N` on, oldest first, and `next` to ask from: at most 100 events
  and 256 KiB a page. Ids have no gap and commit in order, so a reader that keeps `next` misses nothing. A repository
  keeps its newest 10,000 events and 16 MiB; the oldest go as new ones come, and `"missed": true` tells a reader that
  was that far behind. So a token that posts without end can push older events out, but not fill the database.

An internal crate of [mek](https://github.com/tinkworks/mek): its API follows what the
rest of the workspace needs and may change
in any release. It is not meant as a standalone library.
