# Admin sign-in: Cloudflare Access

mek's pages, `/`, `/app/`, `/admin/`, `/limits/`, `/runs/` and `/account/`, and the app's JSON under `/api/app/`, are only for the owner while mek is being built. Cloudflare
Access (Zero Trust) signs the owner in at mek's own domain, and mek checks Access's token on every
request to those pages itself, so the Fly address shows nothing either.

## What mek checks

Cloudflare adds `Cf-Access-Jwt-Assertion` to each request it lets through: a JWT signed RS256 by the
team's keys. mek answers a page only when that token

- is signed by a key of `https://<team>.cloudflareaccess.com/cdn-cgi/access/certs`,
- has that issuer and the application's audience tag (AUD),
- is within its validity (60 s of leeway for the clocks),
- names an email of `MEK_ADMIN_EMAILS`.

Anything else is a 403 `forbidden`, whatever the address: a request to `https://mek.fly.dev/` never went
through Cloudflare, so it has no token. Who signs in is Access's policy; `MEK_ADMIN_EMAILS` is a second
lock, so a policy that lets in too many still shows them nothing.

The keys are fetched when a request needs them, never on a timer: once a day, or again when a token
names a key mek hasn't seen, at most once every 30 s. If the fetch fails mek keeps the keys it has
(Cloudflare keeps an old key valid for a week after rotating).

`/api/account*`, which the account pages use, is behind it too, unless `MEK_ACCOUNTS=open`
([accounts.md](accounts.md#who-can-reach-them)). The machines' routes aren't: `/healthz`, `/github/webhook`,
`/daemon/*`, `/api/*` other than `/api/account*` and `/api/app/*`, `/repos/*` and git's `/*/*.git/*` keep their own secrets ([hosting.md](hosting.md#what-a-stranger-can-reach)) and are used at
`https://mek.fly.dev`.

| Variable | What | If unset |
| --- | --- | --- |
| `MEK_ACCESS_TEAM` | the Zero Trust team's name, the `<team>` of `<team>.cloudflareaccess.com` | Access is off: `/` and `/app/` are public, `/admin/`, `/limits/`, `/runs/`, `/api/app/` (runs and code) and, with `MEK_ACCOUNTS=on`, the accounts are a 404, and the boot log says so |
| `MEK_ACCESS_AUD` | the Access application's audience tag, hex | the same, and the log names the variable |
| `MEK_ADMIN_EMAILS` | comma-separated emails that may see the pages | the same |

## The owner's steps

Once, in this order. `<domain>` is mek's domain, on Cloudflare's DNS.

1. **The domain on Fly.** `fly certs add <domain> --app mek`. It prints a `_acme-challenge` CNAME: add it
   in Cloudflare's DNS, not proxied, so Fly can get the certificate while the site itself is proxied.
2. **DNS.** In Cloudflare, a `CNAME` from `<domain>` to `mek.fly.dev`, **proxied** (orange cloud). SSL/TLS
   mode **Full (strict)**. `fly certs show <domain> --app mek` says when the certificate is issued.
3. **Zero Trust team.** In the Cloudflare dashboard, open Zero Trust; the first time, it asks for a team
   name, the `<team>` of `<team>.cloudflareaccess.com`. The free plan is enough.
4. **A sign-in method.** Settings > Authentication > Login methods: add **GitHub** (an OAuth app on
   GitHub with the callback `https://<team>.cloudflareaccess.com/cdn-cgi/access/callback`), and turn on
   two-factor auth on that GitHub account. One-time PIN by email works too, with no OAuth app.
5. **The application.** Access > Applications > Add > Self-hosted: domain `<domain>`, no path (the whole
   site), session 24 h. One policy, **Allow**, Include **Emails**: the owner's email, and Require **Login
   method**: GitHub. Save, then copy the **Application Audience (AUD) Tag** from its overview.
6. **mek.** `fly secrets set MEK_ACCESS_TEAM=<team> MEK_ACCESS_AUD=<aud tag> MEK_ADMIN_EMAILS=<email> --app mek`.
   Fly restarts mek; its log says `/, /app/ and /admin/ only for an admin signed in through Cloudflare Access`.
7. **Check.** `https://<domain>/admin/` asks you to sign in, then says `Signed in as <email>`.
   `curl -i https://mek.fly.dev/` and `curl -i https://<domain>/` (no cookie) answer 403 and Cloudflare's
   sign-in page.

## Acting as yourself on GitHub

The dashboard can do things on GitHub as the person looking at it: GitHub applies their own rights and names
them, not mek. For that they sign in to GitHub once more, to a second GitHub App that only acts as people and has
no private key. mek never uses an installation token for what a person asks.

- **Sign-in** is `/auth/github/start`: GitHub's web flow with a `state` and PKCE, back to
  `https://<domain>/auth/github/callback`. Both are behind Access like every page, so Access's application has to
  cover `/auth/github/*`; one for the whole domain, as in the steps below, does.
- **Nothing is stored on the server.** The person's token is in a `__Host-` cookie in their browser, sealed with
  AES-256-GCM under a key derived (HKDF-SHA256) from the App's client secret, `HttpOnly`, `Secure`,
  `SameSite=Strict`, bound to their Access email and to the token's end, 8 hours at most. No refresh token is kept.
  A sign-in under way is a second cookie, `SameSite=Lax`, for 10 minutes.
- **Signing out** ends the token at GitHub and takes the cookie away. Changing the client secret ends every
  sign-in mek holds.
- **The App's tokens must expire**, or mek refuses the sign-in.
- **A request that changes something** is a `POST` with `Content-Type: application/json`, the header
  `x-mek-action: 1` and mek's own `Origin`; anything else is a 403.

### What they may do

Under `/api/app/repositories/{owner}/{repo}/pulls/{number}/`, for a repository of `MEK_GITHUB_REPOSITORIES`, each
sent to GitHub once with the person's token (wire types in `crates/mek-ux/src/wire.rs`):

| `POST` | Does |
| --- | --- |
| `comments` | a comment under the description |
| `reviews` | approve, request changes or comment, on the head the person saw |
| `threads/{comment}/replies` | a reply in a review thread |
| `line-comments` | a comment on a line of the diff at that head |
| `merge` | merges that head (`sha`) into the branch the person saw, squashed unless asked otherwise, by a way the repository allows |
| `land` | lands the stack the person saw, up to this pull request, as `mek pr land` does ([stacks.md](stacks.md#the-app-built)) |
| `state` | closes or reopens |

- A head that moved is refused (`head_moved`). For a merge GitHub checks it as it merges; for a review and a line
  comment mek checks just before, and GitHub files them under the commit named.
- A pull request retargeted since the person looked is refused (`base_moved`). mek reads the branch just before it
  merges; GitHub's merge can't be asked to check it.
- Merging a change to `.github/workflows` may be refused: the App has no Workflows permission.
- GitHub applies the person's own rights, **a bypass of branch protection included** if they have one.
- A write mek gets no answer to is not sent again: the answer is `outcome_unknown`, within the request's deadline.
- Merges, closes and reopens are written in the action log, under the person's login, as `pull.merge`,
  `pull.close` and `pull.reopen` (a stack's layer that is moved first, as `pull.retarget`), and with `.unknown` after it when GitHub didn't say. mek can't undo them itself.
- The same admin may change mek's own fields of an issue ([issues.md](issues.md#who-may-do-what)). That is written in
  mek's store, not on GitHub, and is in the action log under the same login, as `issue.fields`, with an undo.

| Variable | What | If unset |
| --- | --- | --- |
| `MEK_GITHUB_ACTIONS_CLIENT_ID` | the second GitHub App's client id; not a secret | signing in is off: the routes are a 404, and the boot log names the missing variable |
| `MEK_GITHUB_ACTIONS_CLIENT_SECRET` | its client secret; no default | the same |

It also needs the three variables of Access above and `MEK_PUBLIC_URL` as `https://<domain>`.

### The owner's steps

1. **The App.** GitHub > the organization's settings > Developer settings > GitHub Apps > New GitHub App.
   - Callback URL: `https://<domain>/auth/github/callback` (mek's own: `https://mekkee.com/auth/github/callback`).
   - Tick **Expire user authorization tokens**. Leave "Request user authorization during installation" and
     "Enable Device Flow" unticked.
   - Webhook: untick **Active**.
   - Repository permissions: **Contents**, **Pull requests** and **Issues**, each **Read and write**. Nothing
     else; GitHub adds Metadata: Read.
   - Installable on **Any account** when the configured repositories have more than one owner (mek's own App,
     `mek-actions`, is public), else only on this account. Installing it gives nobody a way in: signing in goes
     through Access.
2. **Secret.** On the App's page, **Generate a new client secret**. Do not generate a private key.
3. **Install** the App (Install App) on each organization that owns a repository of `MEK_GITHUB_REPOSITORIES`,
   for those repositories: a person's token reaches only repositories the App is installed on. mek's own is
   installed on `tinkworks` and `auto-mobile-oss`.
4. **mek.** `fly secrets set MEK_GITHUB_ACTIONS_CLIENT_ID=<client id> MEK_GITHUB_ACTIONS_CLIENT_SECRET=<secret> --app mek`.
5. **Check.** `https://<domain>/auth/github/start` sends you to GitHub and back to `/app/`;
   `https://<domain>/api/app/github` then names your login.
