----------------------------- MODULE ClockDomain -----------------------------
EXTENDS Integers, FiniteSets, TLC
CONSTANT Mode
\* Scaled inputs keep TLC native integers small. Rust repeats each case
\* across 32-bit wire wrap and a much larger boot epoch. Times in us.
VARIABLES process, boot, age
vars == <<process,boot,age>>
Min(a,b) == IF a<b THEN a ELSE b
Now == boot+process
Captured == Now-age
Elapsed == IF age<0 THEN 0 ELSE age
Stamp == CASE Mode="raw" -> Captured
           [] Mode="unbounded" -> process-Min(process,Elapsed)
           [] OTHER -> process-Min(process,Min(Elapsed,500000))
Init == /\ process \in {0,4500,500000,8000000}
        /\ boot \in {10000000,663448000}
        /\ age \in {-10000,0,4500,499999,500000,500001,5000000}
Next == UNCHANGED vars
Spec == Init /\ [][Next]_vars
SameEpoch == Stamp>=0 /\ Stamp<=process /\ (Elapsed<=500000 => Stamp=process-Min(process,Elapsed))
BoundedAge == process-Stamp<=500000
Export == IF Mode="fixed" THEN PrintT(<<process,boot,age+10000,Stamp>>) ELSE TRUE
=============================================================================
