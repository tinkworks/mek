# Provenance: which lines of a push an agent wrote

A spike, and a proposal. Built since: the logic of steps 1, 2 and 4 in `crates/mek-provenance`
(signed records, the log, receipts, witnesses, the replay); `mek hook pre` and `post`, which sign and
send each edit; the server's intake, which logs them (docs/hosting.md, "The provenance log"); and a
pipeline's `provenance()`, which labels a pull request's changed lines from the log in a neutral check.
No provider is trusted, so no line is labeled an agent's until reseetz's proof exists. What follows is the spike as written.

It asks what mek can honestly claim about who wrote the lines of a change, with what evidence,
against whom, and it checks the design with TLA+ and Lean before any code exists
([verification.md](../verification.md)). Written 2026-12-16 for the owner's request to verify
inputs, hook runs and evidence provenance.

## The design under test

The owner's direction of 2026-12-16: a hook's word counts for nothing; a line counts as an agent's
only when mek can prove it, and every other line is **unaccounted**, never assumed human. The chain:

1. **Signed.** After each edit the agent's hook signs `{repository, base commit, path, the file's
   hash before and after, the tool call}` with the user's key.
2. **Sent at the time.** The hook sends the record at once to mek's daemon intake, hashes only. mek
   orders and stamps it on arrival, appends it to a log, and issues a receipt.
3. **Proven.** The record carries reseetz's provider proof that the tool call came from the model's
   response.
4. **Matched.** At the push, mek replays the proven edits on the base commit. Lines they produce are
   the agent's; the push's other lines come in through gap edits and are unaccounted.

## Who controls what

| Party | Controls | Trusted for |
| --- | --- | --- |
| The user's machine | the harness, the hooks, the hook binary, the user's key, the working tree, what is pushed, what is sent and when | nothing |
| The model provider | the responses it sends | nothing beyond sending what it sends; it signs nothing |
| The notary (mek or a reseetz service) | its half of the MPC-TLS session | not colluding with the user |
| mek's server | the intake, the log, the replay, the receipts | labeling by its published rules; **not** for keeping its log honest, which the witness checks |
| A witness | the log checkpoints it cosigns | cosigning only extensions of what it cosigned |

The user's machine is the adversary in every claim below: it may run, skip, patch or lie through any
hook, sign anything with the user's key, and send records late, early or never.

## What mek has today

- **Daemon intake** (`crates/mek-server/src/unpushed.rs`, `daemon.rs`): a local daemon sends a
  change's files as SHA-256 hashes plus a manifest (base commit, paths), uploads only blobs the
  server lacks, and erk scans everything first. It authenticates with **one shared bearer token**.
  It signs nothing, issues no receipt, keeps no append-only log, and prunes changes after 24 hours.
  Steps 1, 2 and 4 are not built; the manifest shape (base commit plus blob hashes) is the seed of 4.
- **reseetz** ([tinkworks/reseetz](https://github.com/tinkworks/reseetz), read 2026-12-16): the
  proxy and capture store exist; signed, chained receipts (formats 1 to 3, v3 cuts out tool calls
  as parts) are specified and tested, with a TLA+ model of the receipt protocol. The provider proof
  (#13 to #15), its binding to a receipt (#51) and the choice of notary are **not built**. Its threat
  model states that a receipt alone shows only "the holder of this key signed these bytes".

## Prior art

Sources were read on 2026-12-16; "not found" means searched for and not found.

**Capture by hooks: a self-report everywhere.**
[git-ai](https://raw.githubusercontent.com/git-ai-project/git-ai/main/README.md) records edits into
Git notes and signs nothing. [agentdiff](https://docs.rs/crate/agentdiff/0.1.30/source/README.md)
signs entries with an ed25519 key in a file on the user's disk.
[Agent Trace](https://agent-trace.dev/) (Cursor, v0.1, RFC, January 2026) is a record format with no
signatures; a candidate for field names, not for trust. None proves anything against the machine's
owner.

**Claude Code's hooks can't see what a proof covers.** PreToolUse gives `tool_input` and
`tool_use_id`, PostToolUse adds `tool_response`; no hook gets the raw API response, a request id or
any provider signature ([hooks reference](https://code.claude.com/docs/en/hooks.md)). The proof must
be made at the HTTPS layer (reseetz's proxy) and joined to the hook's record by `tool_use_id`.

**Hardware keys stop key theft, not lies.** App Attest arrives on macOS 27 for full Mac apps in a
user context, not daemons or command-line tools
([WWDC26 session 201](https://developer.apple.com/videos/play/wwdc2026/201),
[forum](https://developer.apple.com/forums/thread/836329)); a Secure Enclave key is usable from a
daemon through CryptoKit ([forum, correction of November 2026](https://developer.apple.com/forums/thread/786171)).
TPM key attestation proves a key lives in a TPM, not which process asked it to sign
([Microsoft](https://learn.microsoft.com/windows-server/identity/ad-ds/manage/component-updates/tpm-key-attestation)).
On a machine its owner controls, an attested genuine binary still signs whatever input it is fed.

**Logs: rewriting is detected, not prevented.** RFC 9162 says a log can show different clients
different views and must be treated as trusted; detecting that ("gossip") is left open
([RFC 9162 §1, §11.3](https://www.rfc-editor.org/rfc/rfc9162.html)). Sigstore's Rekor v2 went GA on
2025-10-10 on a tile-based log, with witnessing "soon" ([Sigstore](https://blog.sigstore.dev/rekor-v2-ga/));
transparency.dev lists only dev and staging witnesses ([witnesses](https://transparency.dev/witnesses)).

**Attestations.** An edit record fits an [in-toto Statement](https://github.com/in-toto/attestation/blob/main/spec/v1/statement.md)
(subject: the file digest after the edit). [SLSA Build L3](https://slsa.dev/spec/v1.0/requirements)
requires that user-defined steps can't reach the signing key: a hook on the user's machine is at
best L1-like by construction. Running the step in a TEE is how [Kettle](https://arxiv.org/abs/2605.08363)
gets past that for builds.

**Provider proofs (zkTLS).** TLSNotary beta.1 (2026-11-14) supports TLS 1.2; its FAQ also says TLS
1.3 has no immediate plan while the beta post names it the next priority
([beta.1](https://tlsnotary.org/blog/beta1-performance-next-steps), [FAQ](https://tlsnotary.org/docs/faq)).
MPC mode costs about 25 MB fixed, 10 MB per KB sent and 40 KB per KB received (FAQ projections); the
largest published response is 51 KB ([fast reveal](https://tlsnotary.org/blog/2026/05/19/fast-reveal)),
smaller than many model responses; cost at that size: not found. Proxy mode is cheaper and assumes
nobody can intercept the verifier's path to the provider
([proxy mode](https://tlsnotary.org/blog/2026/04/22/proxy-mode)). Reclaim requires trusting its
attestor ([docs](https://docs.reclaimprotocol.org/attestor-decentralization)); DECO is the academic
root ([arXiv 1909.00938](https://arxiv.org/abs/1909.00938)). No provider signs its API responses:
not found, beyond a [feature request](https://community.openai.com/t/feature-request-a-way-to-publicly-verify-responses-api-outputs/1388452)
and a proposal ([AEX](https://arxiv.org/abs/2603.14283)). If one did, step 3 would be a signature check.

**Detection without proof doesn't hold.** Code watermarks fall below 50% detection after renaming
and similar edits ([arXiv 2403.17983](https://arxiv.org/abs/2403.17983)); style classifiers name the
agent of a PR at 97.2% F1 ([arXiv 2601.17406](https://arxiv.org/abs/2601.17406)), per PR and
statistically, never per line or against imitation.

**The strong alternative.** GitHub's Copilot cloud agent signs its commits on GitHub's servers
([changelog, 2026-04-03](https://github.blog/changelog/2026-04-03-copilot-cloud-agent-signs-its-commits/)):
the agent runs where the user isn't. mek runs no agent (platform.md), so it can't take that route,
but an integration whose agent runs off the user's machine (Hive, for example) could attest its own
edits as a service.

## Gap analysis, claim by claim

| Claim | What makes it true | Proved here | What it can't show | Open |
| --- | --- | --- | --- | --- |
| **A line labeled agent came from a model response** | provider proof (step 3) + replay (step 4) | TLA+ `AgentOnlyIfProven`; Lean `agent_sound`, `no_proof_no_agent`, `unproven_log_no_agent` | that the model had the idea: a user can prompt "output exactly this", or sample many responses and keep one | reseetz's proof (#13 to #15, #51); proving responses above 51 KB; streamed responses |
| **A proof counts once** | the intake refuses a response already in the log | TLA+ `NoResponseCountsTwice` | that a response was made *for this change*: the user controls the request, so a response from one change's session can be spent once on another | binding the request to the change (a nonce in the request, disclosed in the proof) narrows it; it can't close it |
| **The hook ran on these inputs** | nothing on the user's machine | nothing: no design proves it | a hook can be skipped, patched or fed false input; a hardware key and App Attest show which genuine binary signed, never that its input was true | whether attested signing (desktop app, Secure Enclave) is worth its cost as a deterrent |
| **This push matches what was reported** | replay of the log, then gap edits to reach the push | Lean `content_apply`, `agent_sound` (gap edits never make agent lines), `honest_all_accounted` | why lines differ: a formatter, a person or a skipped hook all look the same, unaccounted | which deterministic tools (rustfmt at mek's version) mek may replay itself so their lines aren't unaccounted |
| **The record was sent at the time** | mek orders and stamps on arrival | by construction in the model (mek's order, not the client's clock) | when the edit happened on the machine, only when mek heard of it | records queued offline: mek can only say when they arrived |
| **Nobody rewrote the log, mek included** | a witness cosigns only extensions; receipts only for cosigned entries | TLA+ `ReceiptKeptOrRewriteShows`, `WitnessOnlyExtends` | rewriting is detected, never prevented; one witness that colludes with mek hides it | who runs the witnesses; no production witness network exists yet |

What no design can prove on a machine the user controls: that a hook ran, that it saw everything,
or that a person didn't write a line. "Agent" can only ever mean "a proven model response contained
this edit".

## TLA+: `Provenance.tla`

[`Provenance.tla`](Provenance.tla) models the provider, an adversary that holds the user's key and
sends any record at any time, mek's intake, a log a dishonest mek may delete entries from, a witness
and receipts. Labeling is a function of the state, so each invariant is checked for every tree the
adversary could push. Cryptography is assumed: signatures can't be forged, a proof verifies only for
a response the provider sent, a cosignature can't be forged.

| Config | Bounds | Result | Runs |
| --- | --- | --- | --- |
| [`Provenance.cfg`](Provenance.cfg) | lines {a, b}, responses {r1, r2}, changes {c1, c2}, log of 2, one rewrite | no error, 68,642 distinct states, 0.07 s | PRs |
| [`Provenance.deep.cfg`](Provenance.deep.cfg) | the same, log of 3 | no error, 1,728,546 distinct states, 0.92 s | by hand |

Measured 2026-12-29 on an Apple M3 Max, tlala 0.1.7 on 16 threads, with
`scripts/verify.sh tla-all` (the times are the ones it prints).

**Each safeguard has teeth.** With one switch set to `FALSE` in a copy of `Provenance.cfg`, tlala
finds, in under 1 s each:

| Switch off | Invariant broken | Trace |
| --- | --- | --- |
| `RequireProof` | `AgentOnlyIfProven` | the adversary sends a record naming r1 writing `a`; the line is the agent's with no proof of r1 (2 states) |
| `ProofOnce` | `NoResponseCountsTwice` | one sent response backs two records (4 states) |
| `Witnessed` | `ReceiptKeptOrRewriteShows` | mek issues a receipt for an entry the witness never cosigned, deletes the entry, and nothing shows it (4 states) |

To reproduce one: `sed 's/RequireProof = TRUE/RequireProof = FALSE/' docs/verification/Provenance.cfg
> target/no-proof.cfg`, then run `tlala check docs/verification/Provenance.tla --config target/no-proof.cfg`.

## The code's runs: `tlala trace`

`Provenance.tla` is about a design. `scripts/verify.sh trace` checks that the log that ships keeps to it, on runs
([`trace.rs`](../../crates/mek-provenance/src/trace.rs)). A property test drives the real `Log`, `Witness`, `Receipt`
and `Notarized` through random acts: the provider sends, the user submits (with a proof, another call's, a forged one or
none), the witness is asked to cosign, a receipt is asked for, mek restarts, or a dishonest mek deletes an entry. After
each it writes all five variables of the spec as the code has them, and
[`tlala trace`](https://github.com/tinkworks/tlala#trace) checks that each state is a step of `Next` from the one before,
or no change, and that every invariant and `WitnessOnlyExtends` hold. The spec says what may happen, not what must, so the
test itself asserts that a good unused proof counts, an honest log is cosigned and a cosigned entry gets its receipt. A run that strays is shrunk to a short one.
[`Provenance.trace.cfg`](Provenance.trace.cfg) has the bounds, too large to search, so `verify.sh tla-all` leaves it out.

| Broken on purpose in the code | What says so |
| --- | --- |
| a proof backs a second entry | the spec allows no such step |
| any key may notarize, or the notary's signature isn't checked | the spec allows no such step |
| a proof for another tool call counts (both checks removed) | the spec allows no such step |
| a receipt before a cosignature | the receipt doesn't verify; without that check, the spec allows no such step |
| the witness cosigns a log that doesn't extend its last | the spec allows no such step |
| the log puts entries in another order | the spec allows no such step |
| a good proof, an honest log or a cosigned entry is turned away | the test itself |

Where the code and the spec differ:

- **Which entry is proven isn't stored.** `Log` works it out again from the records, in order. If a dishonest mek deletes
  the entry that a proof backed, a later record with the same proof, logged as unproven, is proven in the log made again.
  The spec's `Rewrite` leaves the other entries as they are, so the test leaves such rewrites out. The proof still
  backs one entry only, and a witness that cosigned the deleted entry refuses the new log.
- **A proven record may lie about its hashes.** The log takes it and its proof is spent; the entry's line here is the one the
  proof says the provider wrote. That `label.rs` gives no line of such a record to the agent is that file's own tests' to check.
- **The server has no witness yet.** These runs have one and need its cosignature (`Witnessed = TRUE`). The server makes its log
  with none, which is `Witnessed = FALSE`: there `ReceiptKeptOrRewriteShows` doesn't hold.
- The server around the log (`mek-server`'s `provenance.rs`, its store, two meks at once) isn't in these runs, and in them each
  response has one tool call.

CI runs it on every change to Rust code or to the spec, at a fixed seed, with the tlala that `ci/tools.txt` pins. By hand:
`scripts/verify.sh trace`, at a random seed, or `PBT_MAX_RUNS=4000 scripts/verify.sh trace` for more runs.

## Lean: `provenance-lean/Provenance.lean`

[`Provenance.lean`](provenance-lean/Provenance.lean) models a file as a list of tagged lines, an
edit as "replace `del` lines at `pos` with `ins`", the log as a list of entries naming a response or
none, and a push as the log replayed on the base followed by gap edits that name no response. It
uses core Lean only. Theorems, all proved with no `sorry` and no axiom beyond Lean's standard
`propext` and `Quot.sound` (checked with `#print axioms`):

| Theorem | Says |
| --- | --- |
| `agent_sound` | a line labeled `agent r` is inserted by an entry of the log (never a gap edit) that names `r`, and the provider sent `r` for exactly that edit |
| `no_proof_no_agent` | with no provider proof at all, no line is the agent's, whatever the records claim |
| `unproven_log_no_agent` | if no entry's response is proven for its edit, no line is the agent's |
| `honest_all_accounted` | when every record is proven and the push is exactly the replay, no line is unaccounted |
| `mem_apply`, `replayFrom_agent`, `replayFrom_accounted`, `tagOf_agent`, `start_no_agent` | the lemmas these rest on |
| `content_apply` | tags never change the content an edit produces, so labeling can't change the tree mek compares with the push |

Checked 2026-12-16 with Lean 4.37.0 (elan, `leanprover/lean4:stable`):
`lean docs/verification/provenance-lean/Provenance.lean`, under 2 s. CI checks it with
`tlala prove` (`scripts/verify.sh lean`), which fails on `sorry` or any other axiom, when the
proof or what checks it changes; this file has no dependencies so that it stays cheap to keep. The proofs about the code that ships
are below, under Aeneas.

**Assumed, in both models:** unforgeable signatures; a provider proof that verifies only for bytes
the provider sent (an honest notary, sound TLS, collision-free SHA-256); an unforgeable witness
cosignature; a line stands for its content, so the same text typed by a person after the agent wrote
it is labeled the agent's.

## Aeneas: the code that ships, proved

The models above are about a design; the code that labels lines is
`crates/mek-provenance/src/label.rs`. Its core, which line of one version matches which line of
the next, is [`matching.rs`](../../crates/mek-provenance/src/matching.rs): line ids in, one
`Option<usize>` per line of the new version out. It is written in the subset of Rust that
[Aeneas](https://github.com/AeneasVerif/aeneas) translates (loops, slices, `Vec`, no iterators or
closures), and `label.rs` turns lines into ids (equal text, equal id) and calls it.

[`Matching.lean`](provenance-aeneas/Matching.lean) is Aeneas's translation of that file, committed
as generated. [`MatchingProofs.lean`](provenance-aeneas/MatchingProofs.lean) proves `matches_spec`
about it, for every input whose slices are shorter than `usize::MAX` (a slice of `u32` always is):

| Part | Says |
| --- | --- |
| total | `matches` returns: no panic, no overflow, no index out of bounds, every loop ends |
| `out.length = b.length` | one entry per line of the new version |
| `Sound` | a match is between equal ids: a line keeps a tag only from a line with the same text |
| `Mono` | matched indices increase: no old line's tag is copied to two new lines, and matches never cross |
| `a = b → …` | the same file matches itself line for line: replaying the push itself leaves nothing unaccounted |

These are the code's half of `agent_sound` and `honest_all_accounted`: a tag moves only along a
match, so an agent's tag on a pushed line came from the same text in the replay. That the match is
a *longest* common subsequence is not proved; it changes how many lines keep their tag, never
which tag a line can get.

Still modeled, not proved on code: splitting text into lines and the ids (`label.rs`'s `lcs`), the
hash chain and `apply` in `label`, and Aeneas itself (its translation is trusted, as is Lean's
kernel). Axioms: `propext`, `Classical.choice`, `Quot.sound` (`#print axioms matching.matches_spec`).

`scripts/verify.sh aeneas` translates `matching.rs` again with the release pinned in `ci/tools.txt`,
fails if `Matching.lean` differs, and builds the proofs. It is not in CI: it needs Charon's nightly
toolchain and Mathlib. The e2e test `the_aeneas_proofs_are_of_the_current_matching_rs` is: it pins
the SHA-256 of `matching.rs`'s code, so changing it without translating it again fails `rust`.

Measured 2026-12-17 on an Apple M3 Max, Aeneas and Charon `nightly-2026.12.17-ab0f217`, Lean
4.36.0 with Mathlib 4.36.0: `scripts/verify.sh aeneas` 15 s with Mathlib's cache present; the first
`lake exe cache get` took 2 min 42 s.

## Questions for the owner

1. **Who notarizes?** Proxy mode with mek as the verifier is the cheap option and puts mek on the
   path of every proven model call; MPC mode costs tens of megabytes per call. Which, and for which
   plans?
2. **Who witnesses mek's log?** Without an independent witness, `ReceiptKeptOrRewriteShows` has no
   one to show it to.
3. **Is attested signing worth building?** It proves which genuine client signed, which deters
   casual forging but proves nothing the provider proof doesn't. It would need the desktop app.
4. **Bind proofs to changes?** A nonce in each request narrows cross-change reuse but can't close it.
5. **Which tools may mek replay itself** (formatters at its own versions), so their lines are
   accounted for instead of unaccounted?
6. **Should "agent" ever gate a merge?** Given what it can't show (steering, cherry-picking), it may
   be better as information than as a policy input.
