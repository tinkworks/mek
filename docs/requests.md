# Requests from strangers

A stranger, someone with no role in a tenant, can send one of its repositories a request: not an
issue (docs/platform.md, "Strangers, trust and governance"; #74). Requests are kept where no agent
reads them, so a stranger's words can't reach an agent as instructions.

## Where they are kept

In their own table, `mek_stranger_request` (migration `000012_stranger_requests`), through
`mek_server::requests`: `MemRequests` without a database, `PgRequests` with one, and one contract suite
for both (`stranger_requests_on_test_backend`). No other table refers to it.

## Sending one

`POST /api/repos/{owner}/{repo}/requests` with `{"title": "...", "body": "..."}`, no token. In order,
the cheap checks first:

| Check | Refused with |
| --- | --- |
| `Content-Length` over 64 KiB | 413 |
| not a GitHub owner and repository name | 400 `bad_name` |
| the body read past 64 KiB | 413 |
| not that JSON, or another field | 400 `malformed` |
| an empty title, a title over 200 characters or a body over 4,000, once cleaned | 400 `bad_request` |
| one client (IPv4 address, IPv6 /64): one every 30 seconds, 5 at once | 429 `rate_limited` |
| its network (IPv4 /24, IPv6 /48): one every 10 seconds, 15 at once | 429 `rate_limited` |
| all strangers together: 2 a second, 20 at once | 429 `rate_limited` |
| erk finds a secret in it | 422 `secret`; nothing is kept |
| erk can't scan it | 503 `scan_failed`; nothing is kept |
| mek doesn't serve the repository | 202 `received`; nothing is kept |
| the client had 20 requests kept in this repository in 30 days, or its network 100 | 429 `too_many`; nothing is kept |
| the repository keeps 1,000 requests, or its tenant 3,000 | 429 `full`; nothing is kept |

64 KiB holds a title and body at their longest with every character escaped as a surrogate pair
(two `\u` escapes of four hex digits, 12 bytes), as Python's `json.dumps` writes an emoji.

Text is cleaned as `mek_core::text` cleans what strangers write everywhere: no terminal escape
sequences, no control characters but the newline and the tab, nothing invisible or that reorders a
line. It answers 202 `{"status": "received"}` and nothing else: no id, nothing of what is kept.

**Which repositories take requests.** Those mek acts on, `MEK_GITHUB_REPOSITORIES`, whose tenant a
token in `MEK_API_TOKENS` names, so someone can read them. Both are read at boot, so the check asks
nothing. A request to any other repository is answered like a kept one, after the same checks and
the same rate limits, and dropped. Residuals: `full` and `too_many` come only from a repository mek
serves, so a patient stranger can tell which those are, accepted so that who writes to one learns
that a request wasn't kept; and a kept request takes a database round trip that a dropped one
doesn't.

**Rate limits and shares.** A client is its address: IPv4 whole, IPv6 by its /64; its network is the
IPv4 /24 or IPv6 /48 around it, so rotating addresses in one network meets the network's limits. On Fly
(`FLY_APP_NAME` set) the address is the next-to-last `X-Forwarded-For` entry, over every value of the
header in order. Fly's proxy appends the address it was connected from and then the app's own IP
([Fly's request headers](https://fly.io/docs/networking/request-headers/), e.g. `77.97.0.98,
77.83.142.33`), so the last entry is the same for every stranger and the one before it is the client.
A client can write anything further left, and `Fly-Client-IP` is not read, as Fly's docs don't say a
client's own is replaced. With fewer than two entries, as on a call over Fly's private network, which
passes no proxy, the connection's address is the client. Elsewhere it is always the connection's, as
any client could send the header.

Before relying on the per-client limit, check it on the deployed app: send requests with a forged
`X-Forwarded-For` and see that they still share one client's limit. The buckets and shares reset on
every deploy and restart. People behind one carrier-grade NAT share an address, so they share one
client's limit and share; past it their requests are refused, and the answer says so.

Each client and network also has a share of each repository: 20 and 100 requests kept in 30 days.
Past it the request is refused with `too_many`, so one address can't fill a repository quickly. The
shares and buckets are in memory only, never written with an address, and start again at a restart.
The limiter remembers 4,096 keys (clients and networks); when full it forgets first those whose
bucket has refilled and that hold no kept request, then the one seen longest ago, with its counts.
The client's and network's buckets are asked before everyone's, so a limited client spends nothing
of everyone's. A malformed body spends no token: it costs a parse of at most 64 KiB and never
reaches the database, and the sender can still send it right.

Residual: many networks together (or one that makes the limiter forget its counts by sending from
4,096 others) can still fill a repository; the global limit and the tenant's cap bound what it costs.

**The database.** Only a well-formed request to a served repository, from a client within both limits and
with no secret, reaches Postgres. Such a POST can wake a suspended Neon compute: accepted, and bounded by
the limits above (docs/hosting.md, "How often it asks the database").

## Reading them

`GET /api/repos/{owner}/{repo}/requests` (`?limit=`, at most 100), newest first, to a token of
`MEK_API_TOKENS` whose principal is a person (`user:`) with `maintain` or `admin` in the tenant.
`settings::allows` says no for every agent grant, and the route refuses an agent's principal before it
asks: both answer 403.

No command or MCP tool reads them: `mek-cli`, which makes both from one table of operations, does not
depend on `mek-server` and never names the route. The e2e suite checks that, and asks every public
route with every agent token for a request it holds (`no_agent_token_gets_a_strangers_request_from_any_route`).

Residual: "no agent reads them" rests on the token's principal. An agent run in a maintainer's shell
with the maintainer's own `user:` token (`MEK_TOKEN`, which `mek` and `mek mcp` read from the
environment) can ask the route as that person.

## How long they are kept

For good: the owner's decision (2027-01-01). What mek makes of it, such as how requests are deleted,
is in [issues.md](issues.md#requests): deleting one will hide it, not remove it, and isn't built yet. Nothing expires,
and none is dropped to make room, so a full repository refuses new ones with `full` until its limit is raised.

The version before migration `000049_requests_kept` deleted requests over 30 days old. A deploy can roll back to it, so
a trigger skips every deletion whose transaction hasn't said `set_config('mek.delete_requests', 'on', true)`. After a
rollback that version doesn't show the old requests, but counts them, so it can answer `full` while it shows few.

## Not here yet

What is decided for these, and how a request becomes an issue: [issues.md](issues.md#requests).

- Who sent it. mek has no sign-in yet, so a request is anonymous: a maintainer can't reply, promote
  the person or block them until a stranger signs in with GitHub.
- Deleting them, which hides them: by a maintainer, or by who sent them. And a limit that operators can raise.
- A maintainer's view in the app and a person-only command; the inbox item a new request makes.
