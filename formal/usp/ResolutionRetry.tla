--------------------------- MODULE ResolutionRetry ---------------------------
EXTENDS Naturals, TLC
CONSTANT Mode
\* At most two changes. The last update supersedes the previous timer.
\* A delivery either returns an exact SACK or loses the ACK. A fair network
\* recovery eventually rules out both forms of loss.
VARIABLES issued, known, flight, pending, healthy, path
View == <<issued,known,flight,pending,healthy>>
vars == <<View,path>>
Init == /\ issued=0 /\ known=0 /\ flight=FALSE /\ pending=FALSE
        /\ healthy=FALSE /\ path=0
\* 1 announce, 2 deliver + acknowledge, 3 lose datagram, 4 lose ACK,
\* 5 timer due, 6 network stabilizes, 7 deliver but ACK crosses one retry.
Step(op) ==
    LET send == op=1 \/ (op=5 /\ pending)
    IN /\ issued'=IF op=1 THEN issued+1 ELSE issued
       /\ known'=IF op \in {2,4,7} THEN issued ELSE known
       /\ pending'=IF send THEN Mode#"once"
                   ELSE pending /\ op#2 /\ (op#7 \/ Mode="latest")
       /\ flight'=(send \/ (flight /\ op=6) \/ (op=7 /\ pending))
       /\ healthy'=(healthy \/ op=6)
       /\ path'=8*path+op
       /\ IF Mode="fixed" THEN PrintT(<<path',issued',known',flight',pending'>>) ELSE TRUE
Heal == ~healthy /\ Step(6)
Deliver == flight /\ (Step(2) \/ Step(7))
Poll == ~flight /\ Step(5)
Next == (issued<2 /\ Step(1)) \/ Heal \/ Deliver \/ Poll
     \/ (flight /\ ~healthy /\ (Step(3) \/ Step(4)))
Spec == Init /\ [][Next]_vars /\ WF_vars(Heal) /\ WF_vars(Deliver) /\ WF_vars(Poll)
Recovery == <>[](known=issued /\ ~pending)
==============================================================================
