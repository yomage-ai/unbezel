----------------------------- MODULE EdgeResistance -----------------------------
EXTENDS Integers, FiniteSets, TLC
CONSTANT Mode
\* Outer edge. Logical samples 100 ms apart. 1/2 push 4/2 px, 3 withdraw,
\* 4 hold at edge. A deliberate crossing takes three consecutive samples.
VARIABLES raw, held, streak, crossed, path
View == <<raw,held,streak,crossed>>
vars == <<View,path>>
Init == /\ raw=0 /\ held=0 /\ streak=0 /\ crossed=FALSE /\ path=0
Step(op) ==
    LET x == CASE op=1 -> 4 [] op=2 -> 2 [] op=3 -> -1 [] OTHER -> 0
        d == IF Mode="raw" THEN x-raw ELSE x
        h == IF d<0 THEN 0 ELSE held+1
    IN /\ raw'=x /\ held'=h /\ streak'=IF op=3 THEN 0 ELSE streak+1
       /\ crossed'=(h>=3 \/ (Mode="early" /\ h=2))
       /\ path'=10*path+op
       /\ IF Mode="fixed" THEN PrintT(<<path',h,crossed'>>) ELSE TRUE
Next == ~crossed /\ \E op \in 1..4 : Step(op)
Spec == Init /\ [][Next]_vars
Direction == held=streak
Deliberate == held#streak \/ (crossed=(streak>=3))
=============================================================================
