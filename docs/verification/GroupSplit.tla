----------------------------- MODULE GroupSplit -----------------------------
(***************************************************************************)
(* How mek finds the pull request that broke a red merge-queue group       *)
(* (crates/mek-github/src/split.rs, and worker/split.rs that drives it).   *)
(*                                                                         *)
(* The group is a line of commits on the queue's base. Point 0 is the      *)
(* base; point n is the base with the first n commits. What is named is a  *)
(* commit, and so its pull request where GitHub says whose it is: how mek  *)
(* learns that is not modeled.                                             *)
(*                                                                         *)
(* - goes[p] is how one job really goes at point p: any function at all. A *)
(*   job can fail at a point and pass at a later one, and main can be red  *)
(*   by itself. "silent" is no answer: the job needed a machine, or a file *)
(*   couldn't be read.                                                     *)
(* - A judgment that passes is right. One that fails may be wrong: an      *)
(*   outage that the job took for the code's failure. At most Outages are, *)
(*   the group's own run included. The code answers "no answer" for every  *)
(*   outage it knows of, so this stands for one it doesn't.                *)
(* - A commit's own changes are its step: the job passes on the part       *)
(*   before it and fails with it. One that passes alone and fails only     *)
(*   after an earlier one of the group did break it, and is named.         *)
(* - mek can stop at any moment (a deploy). Then nobody is named, and the  *)
(*   group is red as it was.                                               *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets

CONSTANTS
    Size,     \* how many commits the group holds
    TestBase, \* whether the base is judged before the first commit is named
    Twice,    \* whether a failure is judged a second time before it names a commit
    Outages   \* how many judgments may wrongly say that the job failed

ASSUME Size \in Nat \ {0, 1}
ASSUME TestBase \in BOOLEAN
ASSUME Twice \in BOOLEAN
ASSUME Outages \in Nat

Points == 0..Size

VARIABLES
    goes,    \* how the job goes at each point; the split learns it only by testing
    passed,  \* the newest point where it passed; 0 before any did
    failed,  \* the oldest point where it failed
    tested,  \* the points judged by the split
    state,   \* "splitting", or how it ended: "named" (commit `failed`), "nobody" or "stopped"
    base,    \* how the base went: "untested", "pass" or "fail"
    sure,    \* whether the job failed a second time at `failed`
    left     \* how many wrong judgments may still come

vars == <<goes, passed, failed, tested, state, base, sure, left>>

\* What a judgment of point p may say, and how many wrong ones are left after it.
Says(p) == {<<goes[p], left>>} \cup (IF left > 0 /\ goes[p] # "fail" THEN {<<"fail", left - 1>>} ELSE {})

\* The group's own run failed, rightly or not.
Init ==
    /\ goes \in [Points -> {"pass", "fail", "silent"}]
    /\ left = IF goes[Size] = "fail" THEN Outages ELSE Outages - 1
    /\ goes[Size] = "fail" \/ Outages > 0
    /\ passed = 0
    /\ failed = Size
    /\ tested = {}
    /\ state = "splitting"
    /\ base = "untested"
    /\ sure = ~Twice

InDoubt == failed - passed > 1
Middle == passed + (failed - passed) \div 2
BaseDue == ~InDoubt /\ passed = 0 /\ base = "untested" /\ TestBase

Halve ==
    /\ state = "splitting"
    /\ InDoubt
    /\ tested' = tested \cup {Middle}
    /\ \E said \in Says(Middle) :
        /\ passed' = IF said[1] = "pass" THEN Middle ELSE passed
        /\ failed' = IF said[1] = "fail" THEN Middle ELSE failed
        /\ state' = IF said[1] = "silent" THEN "nobody" ELSE state
        /\ left' = said[2]
    /\ UNCHANGED <<goes, base, sure>>

JudgeBase ==
    /\ state = "splitting"
    /\ BaseDue
    /\ tested' = tested \cup {0}
    /\ \E said \in Says(0) :
        /\ base' = IF said[1] = "pass" THEN "pass" ELSE "fail"
        /\ state' = IF said[1] = "pass" THEN state ELSE "nobody"
        /\ left' = said[2]
    /\ UNCHANGED <<goes, passed, failed, sure>>

JudgeAgain ==
    /\ state = "splitting"
    /\ ~InDoubt
    /\ ~BaseDue
    /\ ~sure
    /\ \E said \in Says(failed) :
        /\ sure' = (said[1] = "fail")
        /\ state' = IF said[1] = "fail" THEN state ELSE "nobody"
        /\ left' = said[2]
    /\ UNCHANGED <<goes, passed, failed, tested, base>>

Name ==
    /\ state = "splitting"
    /\ ~InDoubt
    /\ ~BaseDue
    /\ sure
    /\ state' = "named"
    /\ UNCHANGED <<goes, passed, failed, tested, base, sure, left>>

Stop ==
    /\ state = "splitting"
    /\ state' = "stopped"
    /\ UNCHANGED <<goes, passed, failed, tested, base, sure, left>>

\* The end, spelled out so that any other stuck state is a deadlock.
Over == state # "splitting" /\ UNCHANGED vars

Work == Halve \/ JudgeBase \/ JudgeAgain \/ Name
Next == Work \/ Stop \/ Over
Spec == Init /\ [][Next]_vars /\ WF_vars(Work)

TypeOK ==
    /\ passed \in Points
    /\ failed \in Points
    /\ passed < failed
    /\ tested \subseteq Points
    /\ state \in {"splitting", "named", "nobody", "stopped"}
    /\ base \in {"untested", "pass", "fail"}
    /\ sure \in BOOLEAN
    /\ left \in 0..Outages

\* A commit whose own changes pass is never named.
NamedBrokeIt == state = "named" => goes[failed] = "fail" /\ goes[failed - 1] = "pass"

\* When the only failures are main's own, from the base on, nobody is named.
NobodyOnARedBase == (\A p \in Points : goes[p] = "fail") => state # "named"

\* ceil(log2 Size) parts, and the base. The second judgment, at most one, is not in `tested`.
Log2[n \in 1..Size] == IF n = 1 THEN 0 ELSE 1 + Log2[(n + 1) \div 2]
FewTests == Cardinality(tested) <= Log2[Size] + 1

Ends == <>(state # "splitting")
=============================================================================
