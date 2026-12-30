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
`/daemon/*`, `/api/*` other than `/api/account*` and `/api/app/*`, and `/repos/*` keep their own secrets ([hosting.md](hosting.md#what-a-stranger-can-reach)) and are used at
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
