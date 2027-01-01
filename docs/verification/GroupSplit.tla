----------------------------- MODULE GroupSplit -----------------------------
(***************************************************************************)
(* How mek finds the pull request that broke a red merge-queue group       *)
(* (crates/mek-github/src/split.rs, and worker/split.rs that drives it).   *)
(*                                                                         *)
(* The group is a line of commits on the queue's base, one for each pull   *)
(* request. Point 0 is the base; point n is the base with the first n pull *)
(* requests. The group's own run failed: that is how the job goes at Size. *)
(*                                                                         *)
(* - goes[p] is how one job goes at point p: any function at all. A job    *)
(*   can fail at a point and pass at a later one, and main can be red by   *)
(*   itself. "silent" is no answer: the job needed a machine, or GitHub    *)
(*   was down.                                                             *)
(* - A pull request's own changes are its step: the job passes on the part *)
(*   before it and fails with it. One that passes alone and fails only     *)
(*   after an earlier one of the group did break it, and is named.         *)
(* - mek can stop at any moment (a deploy). Then nobody is named, and the  *)
(*   group is red as it was.                                               *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets

CONSTANTS
    Size,     \* how many pull requests the group holds
    TestBase  \* whether the base is judged before the first pull request is named

ASSUME Size \in Nat \ {0, 1}
ASSUME TestBase \in BOOLEAN

Points == 0..Size

VARIABLES
    goes,    \* how the job goes at each point; the split learns it only by testing
    passed,  \* the newest point where it passed; 0 before any did
    failed,  \* the oldest point where it failed
    tested,  \* the points judged by the split
    state,   \* "splitting", or how it ended: "named" (pull request `failed`), "nobody" or "stopped"
    base     \* how the base went: "untested", "pass" or "fail"

vars == <<goes, passed, failed, tested, state, base>>

Init ==
    /\ goes \in {g \in [Points -> {"pass", "fail", "silent"}] : g[Size] = "fail"}
    /\ passed = 0
    /\ failed = Size
    /\ tested = {}
    /\ state = "splitting"
    /\ base = "untested"

InDoubt == failed - passed > 1
Middle == passed + (failed - passed) \div 2
BaseDue == ~InDoubt /\ passed = 0 /\ base = "untested" /\ TestBase

Halve ==
    /\ state = "splitting"
    /\ InDoubt
    /\ tested' = tested \cup {Middle}
    /\ passed' = IF goes[Middle] = "pass" THEN Middle ELSE passed
    /\ failed' = IF goes[Middle] = "fail" THEN Middle ELSE failed
    /\ state' = IF goes[Middle] = "silent" THEN "nobody" ELSE state
    /\ UNCHANGED <<goes, base>>

JudgeBase ==
    /\ state = "splitting"
    /\ BaseDue
    /\ tested' = tested \cup {0}
    /\ base' = IF goes[0] = "pass" THEN "pass" ELSE "fail"
    /\ state' = IF goes[0] = "pass" THEN state ELSE "nobody"
    /\ UNCHANGED <<goes, passed, failed>>

Name ==
    /\ state = "splitting"
    /\ ~InDoubt
    /\ ~BaseDue
    /\ state' = "named"
    /\ UNCHANGED <<goes, passed, failed, tested, base>>

Stop ==
    /\ state = "splitting"
    /\ state' = "stopped"
    /\ UNCHANGED <<goes, passed, failed, tested, base>>

\* The end, spelled out so that any other stuck state is a deadlock.
Over == state # "splitting" /\ UNCHANGED vars

Work == Halve \/ JudgeBase \/ Name
Next == Work \/ Stop \/ Over
Spec == Init /\ [][Next]_vars /\ WF_vars(Work)

TypeOK ==
    /\ passed \in Points
    /\ failed \in Points
    /\ passed < failed
    /\ tested \subseteq Points
    /\ state \in {"splitting", "named", "nobody", "stopped"}
    /\ base \in {"untested", "pass", "fail"}

\* A pull request whose own changes pass is never named.
NamedBrokeIt == state = "named" => goes[failed] = "fail" /\ goes[failed - 1] = "pass"

\* When the only failures are main's own, from the base on, nobody is named.
NobodyOnARedBase == (\A p \in Points : goes[p] = "fail") => state # "named"

\* ceil(log2 Size) tests, and one of the base.
Log2[n \in 1..Size] == IF n = 1 THEN 0 ELSE 1 + Log2[(n + 1) \div 2]
FewTests == Cardinality(tested) <= Log2[Size] + 1

Ends == <>(state # "splitting")
=============================================================================
