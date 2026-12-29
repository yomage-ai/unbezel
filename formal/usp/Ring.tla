----------------------------- MODULE Ring -----------------------------
EXTENDS Integers, TLC
CONSTANT Mode
\* Two slots, one symbol per block. Use logical positions in the oracle.
\* Each hop is unambiguous relative to the latest received block, even
\* when one slot goes untouched for half a cycle or more.
Half == 8388608
Period == 2*Half
Positions == {0,1,2,3,Half-1,Half,Half+1,Period-3,Period-2,Period-1,Period}
Wire(i) == (Period-2+i) % Period
Diff(i,j) == ((Wire(i)-Wire(j)+Half) % Period)-Half
VARIABLES high, slots, correct
vars == <<high,slots,correct>>
Init == /\ high=0 /\ slots = <<0,-1>> /\ correct=TRUE
\* Decisions: 0 stale, 1 duplicate, 2 ready.
Receive(i) ==
    LET idx == (i % 2)+1
        old == slots[idx]
        d == Diff(i,high)
        top == IF d>0 THEN i ELSE high
        expected == IF i<high-1 THEN 0 ELSE IF old=i THEN 1 ELSE 2
        actual == IF d <= -2 THEN 0
                  ELSE IF old>=0 /\ Wire(old)=Wire(i) THEN 1
                  ELSE IF Mode # "fixed" /\ old>=0 /\ Diff(i,old)<0 THEN 0 ELSE 2
        advanced == [j \in 1..2 |-> IF Mode # "reuse" /\ slots[j]<top-1
                                    THEN -1 ELSE slots[j]]
    IN /\ i-high<Half /\ high-i<Half
       /\ IF Mode="fixed" THEN PrintT(<<high,slots[1]+1,slots[2]+1,i,expected>>) ELSE TRUE
       /\ high'=top
       /\ slots'=IF actual=2 THEN [advanced EXCEPT ![idx]=i] ELSE advanced
       /\ correct'=(actual=expected)
Next == \E i \in Positions : Receive(i)
Spec == Init /\ [][Next]_vars
WithinWindow == \A j \in 1..2 : slots[j] = -1 \/ slots[j]>=high-1
Fresh == correct
========================================================================
