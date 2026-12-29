----------------------------- MODULE Provenance -----------------------------
(***************************************************************************)
(* Which lines of a push mek may call an agent's (docs/verification/       *)
(* provenance.md). A proposal: none of this is built. The model has:       *)
(*                                                                         *)
(* - a model provider that sends responses, each one tool call that writes *)
(*   one line (sent);                                                      *)
(* - the user's machine, the adversary: it holds the user's key, so it can *)
(*   sign and send any edit record at any time, naming any response and    *)
(*   any line, and push any tree. Its hooks may run, lie or not run;       *)
(*   nothing below trusts them;                                            *)
(* - mek's intake, which checks a record and appends it to the log;        *)
(* - the log, which a dishonest mek may rewrite (ServerMayRewrite);        *)
(* - a witness that cosigns the log only as an extension of what it        *)
(*   cosigned before, and receipts mek issues for log entries.             *)
(*                                                                         *)
(* A push is labeled from the log and the pushed tree: a line is the       *)
(* agent's when a proven entry of that change wrote it, and unaccounted    *)
(* otherwise. Labeling is a function of the state, so the invariants check *)
(* it for every tree the adversary could push, without a push action.      *)
(*                                                                         *)
(* Cryptography is assumed, not modeled: a signature can't be forged, so a *)
(* record's signer is whoever holds the key (here, always the adversary);  *)
(* a provider proof verifies only for a response the provider sent (the    *)
(* notary doesn't collude, TLS and SHA-256 hold); the witness's cosignature *)
(* can't be forged. Line content stands for its hash.                      *)
(*                                                                         *)
(* The four switches are the safeguards. Provenance.cfg sets all of them;  *)
(* provenance.md shows what tlala finds with each one turned off.          *)
(***************************************************************************)
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS
    Lines,             \* line contents a tool call may write
    ResponseIds,       \* ids of responses the provider may send
    Changes,           \* changes (repository and base commit) records may name
    None,              \* a record that names no response: a hook's word alone
    MaxLog,            \* bounds the model (a StateConstraint), not the protocol
    MaxRewrites,       \* how many entries a dishonest mek may delete
    RequireProof,      \* the intake counts a line only with a provider proof
    ProofOnce,         \* a response may back one entry only
    Witnessed,         \* a receipt is issued only for what the witness cosigned
    ServerMayRewrite   \* mek itself may delete log entries

ASSUME None \notin ResponseIds
ASSUME MaxLog \in Nat /\ MaxRewrites \in Nat
ASSUME {RequireProof, ProofOnce, Witnessed, ServerMayRewrite} \subseteq BOOLEAN

Response == [id : ResponseIds, line : Lines]
Entry == [change : Changes, rid : ResponseIds \cup {None}, line : Lines]

VARIABLES
    sent,      \* responses the provider sent: the only ones a proof verifies for
    log,       \* mek's log of accepted edit records
    wview,     \* the log as the witness last cosigned it
    receipts,  \* receipts mek issued: an index into the log and the entry there
    rewrites   \* entries a dishonest mek has deleted so far

vars == <<sent, log, wview, receipts, rewrites>>

TypeOK ==
    /\ sent \subseteq Response
    /\ log \in Seq(Entry)
    /\ wview \in Seq(Entry)
    /\ receipts \subseteq [idx : Nat \ {0}, entry : Entry]
    /\ rewrites \in 0..MaxRewrites

IsPrefix(p, s) == Len(p) <= Len(s) /\ SubSeq(s, 1, Len(p)) = p

Proven(r, l) == [id |-> r, line |-> l] \in sent

\* An entry backs a line when mek counts it: with RequireProof only a proven one does; without, a
\* hook's word counts too.
Backs(e) == IF RequireProof THEN e.rid # None /\ Proven(e.rid, e.line) ELSE TRUE

\* The labeling at a push of tree t (a set of lines) for change c.
AgentLines(c, t) ==
    {l \in t : \E i \in 1..Len(log) : log[i].change = c /\ log[i].line = l /\ Backs(log[i])}
Unaccounted(c, t) == t \ AgentLines(c, t)

Init ==
    /\ sent = {}
    /\ log = <<>>
    /\ wview = <<>>
    /\ receipts = {}
    /\ rewrites = 0

\* The provider answers a request with a tool call writing line l.
ProviderSends(r, l) ==
    /\ r \notin {s.id : s \in sent}
    /\ sent' = sent \cup {[id |-> r, line |-> l]}
    /\ UNCHANGED <<log, wview, receipts, rewrites>>

\* The adversary sends a signed record; mek's intake checks it and appends it, stamped by mek's own
\* order. A record that names a response must carry its proof; one that names none is kept as a
\* report and backs nothing (with RequireProof).
Submit(c, r, l) ==
    /\ RequireProof /\ r # None => Proven(r, l)
    /\ ProofOnce /\ r # None => \A i \in 1..Len(log) : log[i].rid # r
    /\ log' = Append(log, [change |-> c, rid |-> r, line |-> l])
    /\ UNCHANGED <<sent, wview, receipts, rewrites>>

\* The witness cosigns the current log only if it extends what it cosigned before; otherwise it
\* refuses, and the inconsistency is evidence anyone can show (~IsPrefix(wview, log)).
Cosign ==
    /\ IsPrefix(wview, log)
    /\ wview # log
    /\ wview' = log
    /\ UNCHANGED <<sent, log, receipts, rewrites>>

\* mek issues a receipt for entry i: with Witnessed, only once the witness has cosigned it.
Issue(i) ==
    /\ i \in 1..Len(log)
    /\ Witnessed => i <= Len(wview)
    /\ receipts' = receipts \cup {[idx |-> i, entry |-> log[i]]}
    /\ UNCHANGED <<sent, log, wview, rewrites>>

\* A dishonest mek deletes entry k from its log.
Rewrite(k) ==
    /\ ServerMayRewrite
    /\ rewrites < MaxRewrites
    /\ k \in 1..Len(log)
    /\ log' = SubSeq(log, 1, k - 1) \o SubSeq(log, k + 1, Len(log))
    /\ rewrites' = rewrites + 1
    /\ UNCHANGED <<sent, wview, receipts>>

Next ==
    \/ \E r \in ResponseIds, l \in Lines : ProviderSends(r, l)
    \/ \E c \in Changes, r \in ResponseIds \cup {None}, l \in Lines : Submit(c, r, l)
    \/ Cosign
    \/ \E i \in 1..MaxLog : Issue(i)
    \/ \E k \in 1..MaxLog : Rewrite(k)

Spec == Init /\ [][Next]_vars

LogBound == Len(log) <= MaxLog

(***************************************************************************)
(* Claims                                                                  *)
(***************************************************************************)

\* A line is labeled the agent's only if the provider sent a response writing it, and an entry of
\* this change names that response.
AgentOnlyIfProven ==
    \A c \in Changes, t \in SUBSET Lines, l \in Lines :
        l \in AgentLines(c, t) =>
            \E i \in 1..Len(log) : /\ log[i].change = c
                                   /\ log[i].line = l
                                   /\ Proven(log[i].rid, l)

\* Every pushed line is labeled exactly once: the agent's or unaccounted, never "human" by default.
LabelsPartition ==
    \A c \in Changes, t \in SUBSET Lines :
        /\ AgentLines(c, t) \cup Unaccounted(c, t) = t
        /\ AgentLines(c, t) \cap Unaccounted(c, t) = {}

\* One response backs one entry: a proof can't be spent on a second change or line.
NoResponseCountsTwice ==
    \A i, j \in 1..Len(log) :
        (i # j /\ log[i].rid # None) => log[i].rid # log[j].rid

\* A receipt's entry is still where the receipt says, or mek's rewrite shows: the witness holds a
\* cosigned log the current one doesn't extend.
ReceiptKeptOrRewriteShows ==
    \A rc \in receipts :
        \/ rc.idx <= Len(log) /\ log[rc.idx] = rc.entry
        \/ ~IsPrefix(wview, log)

\* The witness only ever cosigns extensions: what it holds is a prefix of every log it cosigned.
WitnessOnlyExtends == [][IsPrefix(wview, wview')]_wview

=============================================================================
