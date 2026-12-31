---------------------------- MODULE VideoCommit ----------------------------
EXTENDS Naturals, TLC
CONSTANT Mode
\* 'required' is the independent recovery obligation. Only a complete IDR
\* can discharge it. Consuming the external notification is a separate action.
VARIABLES required, pending, notified, reserved, started, planned, completed, invalidDelta, path
View == <<required,pending,notified,reserved,started,planned,completed,invalidDelta>>
vars == <<View,path>>
Init == /\ required=TRUE /\ pending=TRUE /\ notified=FALSE
        /\ reserved=0 /\ started=0 /\ planned=0 /\ completed=0
        /\ invalidDelta=FALSE /\ path=0

\* Compare ID reservations with started transmissions and LTR advances with
\* complete access units at every step, including after counter wraparound.
Advance(n, event) == IF event THEN (n+1)%3 ELSE n

\* 1 IDR, 2 P, 3 unexplained zero slices (clean skips are covered in
\* EncoderRecovery), 4 codec error, 5/6 failed IDR/P after a
\* prefix, 7 force keyframe, 8 take notification, 9 empty IDR payload.
Step(op) ==
    LET blocked == op=2 /\ pending /\ Mode#"unmet"
        sent == op=1 \/ (op=2 /\ ~blocked)
        partial == op \in {5,6}
        reserve == sent \/ partial \/ (Mode="empty" /\ op=3) \/ (Mode="hollow" /\ op=9)
        promote == sent \/ (Mode="hollow" /\ op=9)
        oldClear == (Mode="consume" /\ op=8) \/ (Mode="prefix" /\ op=5)
                    \/ (Mode="unmet" /\ op=2) \/ (Mode="hollow" /\ op=9)
        oldKeep == (Mode="error" /\ op=4) \/ (Mode="delta" /\ op=6)
        notify == op=8 /\ pending /\ ~notified
    IN /\ required'=IF op=1 THEN FALSE ELSE required \/ op \in 3..7 \/ op=9
       /\ pending'=IF sent \/ oldClear THEN FALSE
                   ELSE IF oldKeep \/ op \in {2,8} THEN pending ELSE TRUE
       /\ notified'=IF op \in {2,8} THEN notified \/ notify ELSE FALSE
       /\ reserved'=Advance(reserved, reserve)
       /\ started'=Advance(started, sent \/ partial)
       /\ planned'=Advance(planned, promote)
       /\ completed'=Advance(completed, sent)
       /\ invalidDelta'=(required /\ sent /\ op=2)
       /\ path'=10*path+op
       /\ IF Mode="fixed" THEN PrintT(<<path',pending',notify,sent,partial,sent /\ op=1,started',completed'>>)
          ELSE TRUE
Next == \E op \in 1..9 : (op=6 => ~required) /\ Step(op)
Spec == Init /\ [][Next]_vars
NoPhantom == reserved=started /\ planned=completed
CleanStart == ~invalidDelta
Obligation == required=pending
=============================================================================
