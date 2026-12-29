--------------------------- MODULE RelayOffer ---------------------------
EXTENDS Naturals, TLC
CONSTANT Mode
\* Sender-side relay preparation. Each task returns at most once but tasks
\* need not complete in offer order. A Stop cancels only its own task.
VARIABLES issued, tasks, stopped, owner, current, agrees, path
View == <<issued,tasks,stopped,owner,current,agrees>>
vars == <<View,path>>
Init == /\ path=0 /\ issued=0 /\ tasks={} /\ stopped={} /\ owner=0
        /\ current=TRUE /\ agrees=TRUE
\* 1 begin, 2 stop, 3 many unrelated stops, 4 ready on UBR3,
\* 5 ready on QUIC, 6 fallback announcement failed, 7 disconnect.
Step(op,id) ==
    LET done == op \in 4..6
        allowed == IF Mode="superseded" THEN id \notin stopped
                   ELSE IF Mode="forgotten" THEN id=issued /\ id \notin stopped
                   ELSE id=owner
        start == done /\ allowed /\ (op#6 \/ Mode="unannounced")
    IN /\ issued'=IF op=1 THEN issued+1 ELSE issued
       /\ tasks'=IF op=1 THEN tasks \cup {issued'}
                 ELSE IF op=7 THEN {} ELSE IF done THEN tasks \ {id} ELSE tasks
       /\ stopped'=IF op=2 THEN stopped \cup {id}
                   ELSE IF op=7 THEN 1..issued
                   ELSE IF op=3 /\ Mode="forgotten" THEN {} ELSE stopped
       /\ owner'=IF op=1 THEN issued'
                 ELSE IF op=7 \/ ((done \/ op=2) /\ id=owner) THEN 0 ELSE owner
       /\ current'=(~start \/ (id=issued /\ id=owner /\ id \notin stopped))
       /\ agrees'=(~start \/ op#6)
       /\ path'=16*path+(IF op=1 THEN 1 ELSE IF op=2 THEN 1+id
                          ELSE IF op=3 THEN 4 ELSE IF op=7 THEN 11 ELSE 2*op-4+id)
       /\ IF Mode="fixed"
          THEN PrintT(<<path',owner',start>>)
          ELSE TRUE
Next == (issued<2 /\ Step(1,0)) \/ (\E i \in 1..issued : Step(2,i))
     \/ Step(3,0) \/ (\E op \in 4..6, i \in tasks : Step(op,i)) \/ Step(7,0)
Spec == Init /\ [][Next]_vars
LatestOnly == current
AgreedTransport == agrees
Pending == owner=0 \/ (owner \in tasks /\ owner=issued /\ owner \notin stopped)
=========================================================================
