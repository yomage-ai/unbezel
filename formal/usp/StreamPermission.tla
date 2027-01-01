-------------------------- MODULE StreamPermission --------------------------
EXTENDS Naturals, TLC
CONSTANT Mode
ExtMode == Mode \in {"extended", "coupled_agent", "blind_lease"}
\* One asynchronous offer on a live connection. A second peer changes its
\* own policy independently. Generation/supersession is covered by RelayOffer.
\* global: 0 Personal Space remote access off, 1 screen denied (input only),
\*         2 screen & remote desktop allowed.
\* peer: 0 inherit, 1 deny, 2 explicit grant.
\* Extended mode models decoupling Personal Space remote access from
\* `agent_auto` (`allow_agent`) and synchronous control-lease release on
\* permission revocation while preserving other valid peers.
VARIABLES global, peer, agent_auto, task, pending, lease,
          continuous, safe, decoupled_ok, lease_ok, path
View == <<global,peer,agent_auto,task,pending,lease,
          continuous,safe,decoupled_ok,lease_ok>>
vars == <<View,path>>
Allowed(g,p) == g#0 /\ (p=2 \/ (p=0 /\ g=2))
EffAllowed(g,p,ag) == IF Mode="coupled_agent" THEN (ag /\ Allowed(g,p)) ELSE Allowed(g,p)
Init == /\ global=2 /\ peer=0 /\ agent_auto=TRUE /\ path=0 /\ safe=TRUE
        /\ task=FALSE /\ pending=FALSE /\ lease=FALSE /\ continuous=FALSE
        /\ decoupled_ok=TRUE /\ lease_ok=TRUE
\* Base ops (1..9, replayed by hub::tests::revocation::tlc_permissions):
\* 1..3 global settings, 4..6 per-peer settings, 7 offer, 8 completion,
\* 9 revoke screen access for another viewer in the same space.
\* Extended ops (10..12, verified in Mode="extended" and new negative controls):
\* 10 toggle automation `allow_agent`, 11 acquire control lease, 12 release lease.
Step(op) ==
    LET grant == EffAllowed(global,peer,agent_auto)
        launch == op=7 /\ grant
        start == op=8 /\ pending /\ grant
        nextGlobal == IF op<=3 THEN op-1 ELSE global
        nextPeer == IF op \in 4..6 THEN op-4 ELSE peer
        nextAgent == IF op=10 THEN ~agent_auto ELSE agent_auto
        nextGrant == EffAllowed(nextGlobal,nextPeer,nextAgent)
        nextPending == (launch \/ (pending /\ op#8
                        /\ (nextGrant \/ Mode="snapshot")
                        /\ (op#9 \/ Mode#"allPeers")))
        nextLease == IF op=11 /\ grant THEN TRUE
                     ELSE IF op=12 THEN FALSE
                     ELSE lease /\ (nextGrant \/ Mode="blind_lease")
                                /\ (op#9 \/ Mode#"allPeers")
    IN /\ global'=nextGlobal
       /\ peer'=nextPeer
       /\ agent_auto'=nextAgent
       /\ task'=(launch \/ (task /\ op#8))
       /\ continuous'=(launch \/ (continuous /\ op#8 /\ Allowed(nextGlobal,nextPeer)))
       /\ pending'=nextPending
       /\ lease'=nextLease
       /\ safe'=(~start \/ continuous)
       /\ decoupled_ok'=(nextGrant = Allowed(nextGlobal,nextPeer))
       /\ lease_ok'=(Allowed(nextGlobal,nextPeer) \/ ~nextLease)
       /\ path'=IF ExtMode THEN 0 ELSE 10*path+op
       /\ IF Mode="fixed"
          THEN PrintT(<<path',Allowed(nextGlobal,nextPeer),nextPending,start>>)
          ELSE IF Mode="extended"
          THEN PrintT(<<global,peer,agent_auto,task,pending,lease,op,
                        Allowed(nextGlobal,nextPeer),nextPending,nextLease,start>>)
          ELSE TRUE
Next == (\E op \in 1..6 : Step(op))
     \/ (~task /\ Step(7))
     \/ (task /\ Step(8))
     \/ Step(9)
     \/ (ExtMode /\ Step(10))
     \/ (ExtMode /\ ~lease /\ EffAllowed(global,peer,agent_auto) /\ Step(11))
     \/ (ExtMode /\ lease /\ Step(12))
Spec == Init /\ [][Next]_vars
ContinuousGrant == safe
PreserveValid == continuous => pending
DecoupledAccess == decoupled_ok
LeaseRevokedWithPermission == lease_ok /\ (~Allowed(global,peer) => ~lease)
==============================================================================
