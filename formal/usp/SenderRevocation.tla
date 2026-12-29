-------------------------- MODULE SenderRevocation --------------------------
EXTENDS Naturals, TLC
CONSTANT Mode
\* One admitted sender. Capture may block, so model its admission separately
\* from submitting Accept. Each packet has its own submission point, even
\* within one frame. A new grant never changes the old worker's stop flag.
\* Stages 0..3 are probing, capturing, accepted and sending. Stage 4 is
\* released. Stage 5 is unwinding after denial without further work.
VARIABLES stage, revoked, allowed, closed, captureOK, controlOK, mediaOK, path
View == <<stage,revoked,allowed,closed,captureOK,controlOK,mediaOK>>
vars == <<View,path>>
Init == /\ stage=0 /\ path=0 /\ allowed=TRUE /\ closed=FALSE /\ revoked=FALSE
        /\ captureOK=TRUE /\ controlOK=TRUE /\ mediaOK=TRUE
\* 1 capture admission after probe, 2 enqueue Accept, 3 submit one packet,
\* 4 revoke, 5 regrant, 6 worker exits. The thread may be descheduled
\* between any two operations, including two fragments of a single frame.
Submit(op) == op \in 1..3 /\ (~closed \/ (op=1 /\ Mode="probe")
                                \/ (op=2 /\ Mode="checkedEarlier") \/ (op=3 /\ Mode="frame"))
Advance(op) ==
    LET submit == Submit(op)
    IN /\ stage'=IF op=6 THEN 4 ELSE IF submit THEN op ELSE IF op \in 1..3 THEN 5 ELSE stage
       /\ revoked'=(revoked \/ op=4)
       /\ allowed'=IF op=4 THEN FALSE ELSE allowed \/ op=5
       /\ closed'=IF Mode="reopen" /\ op=5 THEN FALSE ELSE closed \/ op=4
       /\ captureOK'=~(revoked /\ submit /\ op=1)
       /\ controlOK'=~(revoked /\ submit /\ op=2)
       /\ mediaOK'=~(revoked /\ submit /\ op=3)
       /\ path'=10*path+op
Step(op) == /\ Advance(op)
            /\ IF Mode="fixed" THEN PrintT(<<path',closed',Submit(op),stage'=4>>) ELSE TRUE
CanExit == closed /\ stage#4 /\ Mode#"leak"
Exit == CanExit /\ Advance(6)
Next == (stage=0 /\ Step(1)) \/ (stage=1 /\ Step(2)) \/ (stage \in {2,3} /\ Step(3))
     \/ (allowed /\ Step(4)) \/ (~allowed /\ Step(5)) \/ (CanExit /\ Step(6))
\* Fair scheduling and eventual return from platform/transport calls.
Spec == Init /\ [][Next]_vars /\ WF_vars(Exit)
NoCapture == captureOK
NoAccept == controlOK
NoMedia == mediaOK
Recovery == revoked ~> (stage=4)
==============================================================================
