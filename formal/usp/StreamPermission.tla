-------------------------- MODULE StreamPermission --------------------------
EXTENDS Naturals, TLC
CONSTANT Mode
\* One asynchronous offer on a live connection. A second peer changes its
\* own policy independently. Generation/supersession is covered by RelayOffer.
\* global: 0 master off, 1 input only, 2 screen allowed.
\* peer: 0 inherit, 1 deny, 2 explicit grant.
VARIABLES global, peer, task, pending, continuous, safe, path
View == <<global,peer,task,pending,continuous,safe>>
vars == <<View,path>>
Allowed(g,p) == g#0 /\ (p=2 \/ (p=0 /\ g=2))
Init == /\ global=2 /\ peer=0 /\ path=0 /\ safe=TRUE
        /\ task=FALSE /\ pending=FALSE /\ continuous=FALSE
\* 1..3 global settings, 4..6 per-peer settings, 7 offer, 8 completion,
\* 9 revoke screen access for the other viewer.
Step(op) ==
    LET grant == Allowed(global,peer)
        launch == op=7 /\ grant
        start == op=8 /\ pending /\ grant
    IN /\ global'=IF op<=3 THEN op-1 ELSE global
       /\ peer'=IF op \in 4..6 THEN op-4 ELSE peer
       /\ task'=(launch \/ (task /\ op#8))
       /\ continuous'=(launch \/ (continuous /\ op#8 /\ Allowed(global',peer')))
       /\ pending'=(launch \/ (pending /\ op#8
                     /\ (Allowed(global',peer') \/ Mode="snapshot")
                     /\ (op#9 \/ Mode#"allPeers")))
       /\ safe'=(~start \/ continuous)
       /\ path'=10*path+op
       /\ IF Mode="fixed" THEN PrintT(<<path',Allowed(global',peer'),pending',start>>) ELSE TRUE
Next == (\E op \in 1..6 : Step(op)) \/ (~task /\ Step(7)) \/ (task /\ Step(8)) \/ Step(9)
Spec == Init /\ [][Next]_vars
ContinuousGrant == safe
PreserveValid == continuous => pending
==============================================================================
