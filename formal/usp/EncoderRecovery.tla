----------------------------- MODULE EncoderRecovery -----------------------------
EXTENDS Integers, FiniteSets, TLC
CONSTANT Mode
\* 1 available encoder, 2 known clean VBV skip of a P frame,
\* 3 ambiguous empty output, 4 forced recovery, 5 faults cease.
VARIABLES idr, required, stable, ordinary, path
View == <<idr,required,stable,ordinary>>
vars == <<View,path>>
Init == /\ idr=TRUE /\ required=TRUE /\ stable=FALSE /\ ordinary=FALSE /\ path=0
Step(op) ==
    LET must == op \in {3,4}
        sent == op=1
    IN /\ required'=(must \/ (~sent /\ required))
       /\ idr'=CASE Mode="skip" /\ op=2 -> TRUE
                 [] Mode="unsafe" /\ op=3 -> idr
                 [] OTHER -> must \/ (~sent /\ idr)
       /\ stable'=(stable \/ op=5)
       /\ ordinary'=IF sent THEN ~idr /\ Mode#"spiral" ELSE ordinary /\ ~must
       /\ path'=10*path+op
       /\ IF Mode="fixed" THEN PrintT(<<path',idr',sent,sent /\ idr,op=2>>) ELSE TRUE
Encode == Step(1)
Heal == ~stable /\ Step(5)
Next == Encode \/ Heal \/ (~stable /\ (Step(3) \/ Step(4) \/ (~required /\ Step(2))))
Spec == Init /\ [][Next]_vars /\ WF_vars(Heal) /\ WF_vars(Encode)
CleanSkip == idr => required
Reference == required => idr
Recovery == <>[](ordinary /\ ~idr)
=============================================================================
