-------------------------- MODULE SenderRevocation --------------------------
EXTENDS Naturals, TLC
CONSTANT Mode
ExtMode == Mode \in {"extended", "keep_lease", "agent_kills_remote"}
\* One admitted sender. Capture may block, so model its admission separately
\* from submitting Accept. Each packet has its own submission point, even
\* within one frame. A new grant never changes the old worker's stop flag.
\* Stages 0..3 are probing, capturing, accepted and sending. Stage 4 is
\* released. Stage 5 is unwinding after denial without further work.
\* Extended mode adds synchronous lease release when Personal Space remote
\* access is revoked, and proves that disabling automation (`agent_auto`) or
\* revoking another peer in the same space does not disturb this sender.
VARIABLES stage, revoked, allowed, closed, lease_held, agent_auto,
          captureOK, controlOK, mediaOK, isolatedOK, path
View == <<stage,revoked,allowed,closed,lease_held,agent_auto,
          captureOK,controlOK,mediaOK,isolatedOK>>
vars == <<View,path>>
Init == /\ stage=0 /\ path=0 /\ allowed=TRUE /\ closed=FALSE /\ revoked=FALSE
        /\ lease_held=ExtMode /\ agent_auto=TRUE
        /\ captureOK=TRUE /\ controlOK=TRUE /\ mediaOK=TRUE /\ isolatedOK=TRUE
\* Base ops (1..6, replayed by usp_stream::revocation::worker_path):
\* 1 capture admission after probe, 2 enqueue Accept, 3 submit one packet,
\* 4 revoke remote access for this peer, 5 regrant, 6 worker exits.
\* Extended ops (7..8, verified in Mode="extended" and new negative controls):
\* 7 toggle automation `allow_agent`, 8 revoke another peer in the same space.
Submit(op) == op \in 1..3 /\ (~closed \/ (op=1 /\ Mode="probe")
                                \/ (op=2 /\ Mode="checkedEarlier") \/ (op=3 /\ Mode="frame"))
Advance(op) ==
    LET submit == Submit(op)
        falseAgentStop == op=7 /\ agent_auto /\ Mode="agent_kills_remote"
        nextClosed == IF Mode="reopen" /\ op=5 THEN FALSE
                      ELSE closed \/ op=4 \/ falseAgentStop
        nextLease == IF op=4 /\ Mode#"keep_lease" THEN FALSE ELSE lease_held
        nextAgent == IF op=7 THEN ~agent_auto ELSE agent_auto
    IN /\ stage'=IF op=6 THEN 4 ELSE IF submit THEN op ELSE IF op \in 1..3 THEN 5 ELSE stage
       /\ revoked'=(revoked \/ op=4)
       /\ allowed'=IF op=4 THEN FALSE ELSE allowed \/ op=5
       /\ closed'=nextClosed
       /\ lease_held'=nextLease
       /\ agent_auto'=nextAgent
       /\ captureOK'=~(revoked /\ submit /\ op=1)
       /\ controlOK'=~(revoked /\ submit /\ op=2)
       /\ mediaOK'=~(revoked /\ submit /\ op=3)
       /\ isolatedOK'=~falseAgentStop
       /\ path'=IF ExtMode THEN 0 ELSE 10*path+op
Step(op) == /\ Advance(op)
            /\ IF Mode="fixed" THEN PrintT(<<path',closed',Submit(op),stage'=4>>)
               ELSE IF Mode="extended"
               THEN PrintT(<<stage,revoked,allowed,closed,lease_held,agent_auto,op,
                             closed',Submit(op),stage'=4,lease_held'>>)
               ELSE TRUE
CanExit == closed /\ stage#4 /\ Mode#"leak"
Exit == CanExit /\ Advance(6)
Next == (stage=0 /\ Step(1)) \/ (stage=1 /\ Step(2)) \/ (stage \in {2,3} /\ Step(3))
     \/ (allowed /\ Step(4)) \/ (~allowed /\ Step(5)) \/ (CanExit /\ Step(6))
     \/ (ExtMode /\ Step(7)) \/ (ExtMode /\ Step(8))
\* Fair scheduling and eventual return from platform/transport calls.
Spec == Init /\ [][Next]_vars /\ WF_vars(Exit)
NoCapture == captureOK
NoAccept == controlOK
NoMedia == mediaOK
LeaseClearedOnRevoke == revoked => ~lease_held
OtherPeerIsolated == isolatedOK
Recovery == revoked ~> (stage=4)
==============================================================================
