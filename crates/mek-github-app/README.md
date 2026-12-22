# mek-github-app

The part of a GitHub App that [mek](https://github.com/tinkworks/mek) and
[waaagh](https://github.com/tinkworks/waaagh) share, so that a security fix is made once
(tinkworks/waaagh#839, decided 2026-12-22; mek#559):

- `Signature` reads GitHub's `X-Hub-Signature-256` header, and `WebhookSecret::verify` checks it
  over the exact bytes received, in constant time (ring's `hmac::verify`). Check it before the body
  is parsed.
- `WebhookSecret::new` refuses a secret shorter than `MIN_SECRET` (20 characters): with none, the
  webhook stays off.
- `AppKey` reads the App's private key (PKCS#1 PEM, or that in base64) and signs the App's token, a
  JWT (RS256, `iat` a minute back, `exp` nine minutes ahead). `Secret` holds a token.

The webhook secret, the key and the tokens show nothing in `Debug` and have no `Display`. The crate
logs nothing and has no error type: a parse that fails answers `None`, which says nothing about the value.

## Using it from another repository

waaagh pins it at a commit of mek's main; it is not on crates.io, and its API follows what mek and
waaagh need:

```toml
mek-github-app = { git = "https://github.com/tinkworks/mek", rev = "<a commit of main>" }
```

Cargo finds the crate inside mek's workspace and takes the dependencies' versions from mek's root
`Cargo.toml`.

## Border

What moves here is what each module uses, not what is about mek. The crate depends on `base64`,
`ring`, `rustls-pki-types` and `serde_json`, which waaagh builds too, and on no other mek crate; its
tests also use `mek-testkit` (a dev-dependency, which waaagh never builds). `border.rs`'s tests fail when
`Cargo.toml` or `BUILD.bazel` names anything else, a crate that logs included.

Nothing about pipelines, runs, the lock check, settings or the secret masking of mek's logs is here,
and none of it will be: those stay in `mek-github`, as do the events mek acts on, its queue and what it
does with a delivery (`Receiver`).

Still in `mek-github`, to move later (mek#564):

- the client for GitHub's API (`api.rs`): installation tokens and their cache, `ETag`s, rate limits,
  and posting and updating checks. It names mek's runs, mirror, lock check and settings, and answers in
  `mek-client`'s types, so it moves once those are apart from it;
- the parts of a webhook's payload that any event has (its repository and installation), with that client.
