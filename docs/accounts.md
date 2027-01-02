# Accounts

The owner's decision (2026-12-18): besides sign-in with GitHub, people sign up on mek with an email address
and a password, verify the address, and sign in with two-factor, as GitHub and Cloudflare offer. This
changes "sign-up with GitHub only, for now" in [platform.md](platform.md) and issue #63. Admin sign-in
through Cloudflare Zero Trust is separate work.

## Steps

One pull request each, in this order. `mek serve` serves accounts only with `MEK_ACCOUNTS` set, once mail is
set up ([Mail](#mail)): `on` for admins only, `open` for anyone ([Who can reach them](#who-can-reach-them)).

1. **Accounts and password sign-in** (`crates/mek-accounts`, migration `000014_accounts`). Built.
2. **Email** through Cloudflare Email (the owner's choice): the verification link, password reset, and
   emails for a changed password, changed two-factor and new recovery codes (migration
   `000016_account_mail`). Built.
3. **Authenticator app (TOTP) and recovery codes**, and sudo mode: a fresh password or second factor before
   anything sensitive, kept for 2 hours (migration `000015_two_factor`). Built.
4. **Passkeys and security keys** (WebAuthn), for sign-in without a password, as the second step after
   one, and for sudo mode (migration `000019_passkeys`). Built. `webauthn-rs` needs OpenSSL, which mek
   doesn't build with, so mek verifies ES256 and Ed25519 itself on `ring` (`webauthn.rs`, `cbor.rs`).
5. **Devices and the security log**: every signed-in device with sign-out of one or all, every sign-in,
   failure and security change, an email for a sign-in from a new browser, and account deletion
   (migration `000020_account_security`). Built.
6. **The pages and the command line**: the sign-up, sign-in and security pages ([Pages](#pages)), built;
   and `mek auth login` by a device code the person approves on those pages (RFC 8628, migration
   `000022_account_device`), built ([Command line](#command-line)).

## How it is kept safe

- **Passwords** are kept as Argon2id with OWASP's minimum: 19 MiB, 2 passes, 1 lane, a 16-byte salt from
  the system's generator, a 32-byte output, in the PHC string format (`$argon2id$v=19$m=19456,t=2,p=1$...`).
  The string carries its cost, so a sign-in with a hash made at a lower cost writes a new one.
- **The rule for a new password** is GitHub's: 15 characters, or 8 with a digit and a lowercase letter;
  at most 128; never the account's own address. No other composition rule (NIST SP 800-63B).
- **Breached passwords** are refused at sign-up and at a reset. mek asks Have I Been Pwned's range API for the first 5
  hex digits of the password's SHA-1, and nothing else leaves mek; the answer lists the rest of every breached
  password that starts so, padded to hide how many. Without an answer within 3 seconds the password is allowed, and
  the log says that it wasn't checked. At a reset, 10 passwords are checked, then one a minute per account.
  `MEK_BREACH_CHECK=off` turns the check off.
- **Addresses** are folded to lowercase, so two accounts never differ only in case. Quotes, spaces,
  control characters and a domain without a dot are refused.
- **Sessions** are 32 random bytes, handed to the browser once in the cookie `__Host-mek_session`
  (`Secure`, `HttpOnly`, `SameSite=Lax`, `Path=/`). mek keeps only the token's SHA-256, so a copy of the
  database signs no one in. A session ends after 14 days unused, 90 days in all, or at sign-out, which ends
  it on the server too. Its last use is written at most once a minute.
- **Another site can't act for a signed-in person.** Every `POST` needs `Content-Type: application/json`,
  which a form can't send and which needs a preflight mek never answers, and an `Origin` that is mek's own.
- **No probing for accounts.** A sign-up for an address that has an account answers 202 as for a new one,
  and changes nothing. A sign-in says only "the email address or the password is wrong", after the same
  Argon2id work: an address with no account is checked against a dummy hash.
- **Rate limits**, in memory per process: sign-in 20 tries per network, then one every 30 seconds, and 10
  per address, then one every 5 minutes; sign-up 5 per network, then one every 10 minutes. An IPv6
  network is its /64. A refused try isn't counted, a form the rule refuses costs nothing, and a
  sign-in that succeeds gives its tries back, so guessing at someone's address slows it but never locks
  its owner out. 429 answers carry `Retry-After`.
- **Two-factor**: codes from an authenticator app (RFC 6238: HMAC-SHA-1, 30 seconds, 6 digits, one step
  early or late), never the same step twice, even by two sign-ins at once; or one of ten recovery codes
  (`xxxxx-xxxxx`, 40 random bits each, kept as SHA-256, used once). A sign-in with two-factor on sets a
  `__Host-mek_challenge` cookie instead of a session, good for 5 minutes and 5 codes a minute per account.
- **The app's secret** is sealed with AES-256-GCM under `MEK_ACCOUNTS_KEY`, bound to the account's id. Without
  the key, two-factor can't be turned on, and an account that has it can't finish signing in: it fails closed.
- **Sudo mode**: turning two-factor on or off and new recovery codes need a sign-in, a password or a code
  within the last 2 hours (`POST /api/account/sudo`), as on GitHub.
- **Mailed links** carry 32 random bytes after `#`, so the token never reaches a server log or another
  site's `Referer`; the page posts it back. mek keeps only its SHA-256 and takes it once. A verification
  link works for a day, a reset link for an hour; using one stops the account's other links of its kind.
- **No probing by mail either.** A sign-up for a taken address mails its owner that someone tried, and
  changes nothing. Asking for a reset answers 202 before looking the address up: the lookup and the mail
  run after the answer. Mail on request is limited to 3 per address per 20 minutes, whoever asks, so mek
  can't be used to flood a mailbox; reset requests also count per network.
- **A reset** sets the password, signs every device out, verifies the address (the link came to it), and
  mails the owner. It signs no one in: with two-factor on, the next sign-in still asks for a code, so a
  mailbox alone never opens such an account. A password mek refuses keeps the link for another try. It also ends
  sign-ins waiting for a code and command lines approved but not yet signed in, and removes the passkeys added before
  the address was verified; the mail says so if there were any. The reset is one transaction, and it moves the account
  to its next generation: what is written for an account names the generation its person proved themselves at, and is
  refused if that is over.
- **The owner is mailed** of a changed password, two-factor turned on or off, new recovery codes, a
  sign-in from a new browser and a deleted account.
  Every such mail says what to do if it wasn't them.
- **Passkeys** are added in sudo mode, at most 20 per account, and the owner is mailed when one is added
  or removed. mek asks for a discoverable credential, user verification and no attestation, and checks
  every step of WebAuthn's registration and sign-in that applies without attestation: the ceremony's type,
  the challenge, the origin (and not cross-origin), the RP ID's hash, user presence and verification, the
  algorithm (ES256 or Ed25519 only), the signature over the authenticator data and the client data's
  hash, and a signature counter that goes forward (0 on both sides is a passkey that keeps none; one that
  goes back is a cloned authenticator, refused). A challenge is 32 random bytes for one ceremony and,
  but for a sign-in without a password, one account; mek keeps its SHA-256, takes it once, and it lapses
  after 5 minutes. A passkey alone signs in only if it verified its person (PIN or biometric), so it is
  two factors in one and no code is asked; as the second step or for sudo mode, presence is enough.
  Passkeys are bound to mek's host (`MEK_PUBLIC_URL`): without one they are off.
- **Devices**: each session notes a short label for its browser and system ("Firefox on macOS", from
  `User-Agent`; never the whole header) and its network, the /64 for IPv6. Its person sees every session
  and ends one, or all but the one they use, with no sudo mode: ending a session only takes access away.
  A session's id there is the first 16 hex digits of its token's SHA-256: it names it, it can't be used.
- **The security log** keeps, for 90 days, sign-ins, wrong passwords for the account, sign-outs, ended
  sessions, a verified address, a changed password, two-factor on or off, new recovery codes and passkeys
  added or removed, with the network and the device's label; `GET /api/account/events` shows the latest
  100. Wrong passwords in a row are one entry, with their count and the first and last time, and the network if they
  came from one (migration `000043_account_event_count`). A wrong password is written in the background after the
  answer, so the time it takes doesn't say whether the address has an account.
- **A new browser**: a sign-in from a browser and system the account hasn't signed in from within 90 days
  mails the owner its label and network, but not the first sign-in within an hour of sign-up (decided by
  the account's age, so a log flooded or trimmed can't make a later sign-in look like the first).
- **Deleting the account** takes sudo mode and the address typed again (`{"confirm": "..."}`, 400 `confirm`
  if it differs). Everything kept for the account goes with it, in one statement (every table refers to
  the account `ON DELETE CASCADE`); the owner is mailed, and the address can sign up again.
- **Hashing** runs off the async workers, at most 4 at a time, so a burst of sign-ins slows sign-ins only.
- **Logs** never hold a password, a token, a hash or an address: a sign-in logs the account's id.

## Routes

`GET /api/account`, and `POST` to `/api/account/` `signup`, `signin`, `signin/code`, `signout`, `sudo`,
`2fa/totp`, `2fa/totp/confirm`, `2fa/recovery`, `2fa/off`, `verify`, `verify/resend`, `reset/start`,
`reset`, `term`, `passkeys/options`, `passkeys/add`, `passkeys/remove`, `passkey/challenge`,
`passkey/signin`, `sessions/end`, `sessions/end-others`, `delete`, `device/code`, `device/token`,
`device/lookup`, `device/decide` and `device/signout`, and `GET /api/account/passkeys`,
`/api/account/sessions` and `/api/account/events`; the README's API table says what each answers. The
links lead to `/account/verify#<token>` and `/account/reset#<token>`.

## Pages

`/account/` is mek's own pages, not the app's: one HTML page that draws sign-in, sign-up, a forgotten
password, the mailed links and the security settings from its path, with its own script and style sheet
(`crates/mek-server/src/account_pages/`). They aren't in the Rune app because they must work before
anyone is signed in, and a passkey needs the browser's `navigator.credentials`, which the app can't call.

- **The policy** lets the page run only its own script and style and talk only to its own origin; no
  inline script, no library, nothing from another site, and no one may frame it. Text from the server goes
  in as text, never as HTML (a test keeps `innerHTML` out). No `Referer` is sent.
- **A mailed link's token** is after `#`: the page reads it, takes it out of the address bar at once, and
  posts it. A reset link's token is kept for the tab only, so a password the rule refuses can be tried
  again.
- **Sudo mode**: a change that needs it asks for the password, a code or a passkey in a dialog, then runs
  again.
- **After sign-in** the page goes where `?next=` says, only if that is a path on mek's own site.
- **The authenticator app** is set up from a QR code of the `otpauth://` link, its key shown in groups of
  four, or the link itself on the device that has the app. mek draws the code itself
  (`mek_accounts::qr`, checked against Project Nayuki's encoder): `POST /api/account/2fa/totp` answers
  its rows of `0` and `1` as `"qr"`, and the page draws them as SVG.

## Who can reach them

The owner's decision (2026-12-28): accounts are private while mek is being built.

- **`MEK_ACCOUNTS=on`**: every page under `/account` and every route under `/api/account` asks for an admin's
  Cloudflare Access token first, as mek's other pages do ([access.md](access.md)), and answers 403 without
  one. A session, a cookie or a command line's token doesn't replace it. With Access not configured, or a
  variable of it malformed, accounts are off (404) and the boot log says so. Use mek's own domain, which
  Access covers, with no Zero Trust application of their own for these paths: a **Bypass** there adds no
  token, so the admin would get the 403 too.
- **`MEK_ACCOUNTS=open`**: anyone may sign up and sign in; mek's own checks above are the only ones. On a
  domain that Access covers, also add in Zero Trust an application for the paths `/account` and
  `/api/account` with a **Bypass** policy for **Everyone**; `/`, `/app/` and `/admin/` stay the admins'.

## Command line

Only with `MEK_ACCOUNTS=open`: a command line has no Access token, so with `on` its routes answer it 403 and
`mek auth` says that the server keeps accounts private; `logout` then only forgets the token, and the account page
ends the session.

`mek auth login` signs the command line in without a password or a code ever going through it (RFC 8628's
device flow):

1. It posts to `/api/account/device/code` and prints a link, `/account/device?code=BCDF-GHJK`. The code is
   8 letters from 20 consonants (no vowels, so it spells no word), good for 15 minutes, 5 asked per network
   every 2 minutes.
2. Its person opens the link in a browser where they are signed in, sees the code, the device
   (`mek on linux`) and the network it came from, and approves in sudo mode, or denies. Approving is
   a decision once: a code decided can't be decided again. An account looks up or decides at most 10
   codes a minute, so no one guesses another person's code.
3. Meanwhile it polls `/api/account/device/token` every 5 seconds (`slow_down` adds 5, as the RFC says).
   Once approved, the first poll takes the session; the code is gone after that.

- **Its session** is the account's like any other: it is in the devices list and the security log, with
  "mek" as its device, and ends from there. It never has sudo mode, and is kept under another digest
  than a browser's (`cli:` before the token), so a version that a deploy rolls back to can't take it as a
  cookie. It works only as an
  `Authorization: Bearer` token, and a browser's cookie never does, so a token copied out of the file
  can't be put in a browser, and a page's cookie can't be sent by a script that holds no cookie jar.
- **The token** is kept in `hosts.toml` in `$XDG_CONFIG_HOME/mek` (else `~/.config/mek`; `%APPDATA%\mek`
  on Windows), filed under the server's URL, in a folder only its user can open (0700) and a file only they
  can read (0600), written beside it and moved in place: the owner's decision (2026-12-19), as `gh` does.
  `MEK_TOKEN`, when set, wins. `mek auth status` says who it is signed in as and where the token is from;
  `mek auth logout` ends the session on the server first, then forgets the token.
- **What takes it:** `mek settings` and `mek session`, with the role the account has in the tenant
  ([Roles in a tenant](#roles-in-a-tenant)).
- **Not yet:** the requests, people and limits routes take the tokens of `MEK_API_TOKENS` only, so for them
  `MEK_TOKEN` is still the way in.

## Roles in a tenant

An account may do nothing in a tenant until an admin of it gives the account a role there: `read`, `triage`,
`write`, `maintain` or `admin`, as a person in `MEK_API_TOKENS` has ([settings.md](settings.md)). The
settings and sessions routes then take the account's command-line session as they take such a token.

- **Who gives one:** a person with `admin` in the tenant, by a token of `MEK_API_TOKENS` or by their own
  account. Never an agent, nor a request that says an agent sent it. Only a token gives `admin` itself, so a
  stolen session can't make another admin:

  ```
  curl -X PUT https://mekkee.com/api/owners/OWNER/access/ACCOUNT_ID \
    -H "Authorization: Bearer $MEK_TOKEN" -d '{"role": "admin"}'
  ```

  The account's id is in `mek auth status`. `DELETE` the same path takes the role away, and
  `GET /api/owners/OWNER/access` lists the roles and the latest 100 changes.
- **Only a verified address** gets a role: an address mistyped at sign-up is someone else's, who could take
  the account and its role with a password reset.
- **It is read on every request,** so a role taken away, or a session ended, counts at once. A `PUT` is
  checked again once its body is there; a change of a role is checked in its own transaction, one at a time per
  tenant.
- **Only with `MEK_ACCOUNTS=open`.** While accounts are private, these routes take no account's session, since
  they can't ask for Cloudflare Access, and the `access` routes are a 404.
- **Never a browser's session,** as a cookie or as a bearer token.
- **The logs** name the account by its id, `account:ID`, and an agent that used its session
  `agent:mek for account:ID`, which may change settings only if the account may. Entries outlive the account, and deleting
  it logs each role it gave up.
- **App sessions** ([sessions.md](sessions.md)) are the account's own, the same in every tenant; a command line
  needs a role in one to read them, the app with the browser's sign-in doesn't. They go with the account.
- Kept in `mek_account_grant` and `mek_account_grant_log` (migration `000036_account_grants`).
- **Not yet:** `mek access grant`, `revoke` and `list`, and a page for them.

## Change request or pull request

The owner's decision (2026-12-19): sign-up asks each person what they call a proposed change, a change
request (mek's own word) or a pull request, and the app says their word in every label that names one:
tabs, titles, actions and the palette. They change it in their settings (the "You" menu and the palette).

- The sign-up form may send `"term"` with the address and password; a sign-up for a taken address keeps
  nobody's answer, as it changes nothing else. If keeping it fails, the sign-up still succeeds and mails
  its link; the answer is asked again. `GET /api/account` answers `"term": null` until the person picks;
  `POST /api/account/term` changes it.
- Like the verification link's write, keeping the answer is work only a new account's sign-up does, so the
  two answers can differ in time by one write. The Argon2id hash both do dwarfs it.
- The app's sample surfaces read the word from `GET /api/account` as they open, with the browser's cookie, open the
  welcome when `term` is `null`, and post an answer or a switch to `/api/account/term`. Signed out, with accounts
  off, or on the desktop, the word lasts for the window and the welcome opens only at its address,
  `/app/welcome?sample`. The screens over real repositories always say "pull request".
- It is a preference, not a security change: it needs no sudo mode and mails no one. It is kept in
  `mek_account_term` (migration `000018_account_term`), one row per account that picked.
- The words are `mek_ux::term`: a new label of the app that names a change fails its test until it says
  both. Commands keep their names (`mek pr ...`), so a script works whoever runs it.

## Mail

`mek serve` sends through Cloudflare Email's REST API (`POST
https://api.cloudflare.com/client/v4/accounts/{account}/email/sending/send` with an API token), in the
background, so no answer waits on it or says by its timing whether mail went out. A failure is logged with
the status and Cloudflare's error codes, never the mail or the address. Setting it up:

1. In the Cloudflare dashboard, onboard the sending domain in Email Service (Cloudflare adds its DNS
   records). Until then Cloudflare refuses with 403 `sender_not_configured`.
2. Create an API token that may send email for the account.
3. Set the Fly secrets `MEK_MAIL_ACCOUNT_ID`, `MEK_MAIL_TOKEN` and `MEK_MAIL_FROM` (an address on that
   domain), and `MEK_PUBLIC_URL` if mek is reached at another address than `https://<app>.fly.dev`
   ([hosting.md](hosting.md)). Then `MEK_ACCOUNTS=on`, or `open`. Every answer is `Cache-Control: no-store`.

## Not yet

- An unverified account can sign in, and nothing else depends on verification yet; what an unverified
  account may not do comes with the features that need it (sign-in with GitHub linking, notifications).
- Agents: account changes will be person-only operations (`Safety::Person`), and a password or code is
  never a flag, a file or an MCP argument; `mek auth` has no MCP tool.
