----------------------------- MODULE VideoRecovery -----------------------------
EXTENDS Integers, TLC
CONSTANT Mode
\* 1 ordinary frame, 2 recovery frame built on the confirmed reference, 3 keyframe,
\* 4 a lost frame breaks the chain, 5 the decoder drops its stored pictures,
\* 6 faults cease and every further frame is the one the viewer asked for.
\* asked: 0 nothing, 1 recovery frame, 2 keyframe.
VARIABLES synced, stored, known, asked, failed, stable, path
View == <<synced,stored,known,asked,failed,stable>>
vars == <<View,path>>
Init == /\ synced=TRUE /\ stored=TRUE /\ known=TRUE /\ asked=0
        /\ failed=FALSE /\ stable=FALSE /\ path=0
Record(op) ==
    /\ path'=10*path+op
    /\ IF Mode="fixed" THEN PrintT(<<path',synced',asked'>>) ELSE TRUE
Frame(op) ==
    LET ok == op=3 \/ (op=2 /\ stored) \/ (op=1 /\ synced)
        gone == op=2 /\ ~ok /\ Mode#"multi"
    IN /\ synced'=ok /\ stored'=(op=3 \/ stored)
       /\ known'=(op=3 \/ (known /\ ~gone))
       /\ asked'=IF ok THEN 0 ELSE IF known' THEN 1 ELSE 2
       /\ failed'=(op=2 /\ ~ok) /\ UNCHANGED stable /\ Record(op)
Lose == /\ synced'=FALSE /\ failed'=FALSE /\ asked'=IF known THEN 1 ELSE 2
        /\ UNCHANGED <<stored,known,stable>> /\ Record(4)
Drop == /\ synced'=FALSE /\ stored'=FALSE
        /\ UNCHANGED <<known,asked,failed,stable>> /\ Record(5)
Heal == ~stable /\ stable'=TRUE /\ UNCHANGED <<synced,stored,known,asked,failed>> /\ Record(6)
Answer == stable /\ Frame(IF asked=2 /\ Mode="deaf" THEN 2 ELSE asked+1)
Next == Answer \/ Heal \/ (~stable /\ ((\E op \in 1..3 : Frame(op)) \/ Lose \/ Drop))
Spec == Init /\ [][Next]_vars /\ WF_vars(Heal) /\ WF_vars(Answer)
Escalate == failed => asked=2
Recovery == <>[]synced
=============================================================================
