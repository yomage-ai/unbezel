----------------------------- MODULE Session -----------------------------
EXTENDS Naturals, TLC
CONSTANT Mode
VARIABLES issued, pending, active, backup, replies, retiring, safe
vars == <<issued,pending,active,backup,replies,retiring,safe>>
Init == /\ issued=0 /\ pending=0 /\ active=0 /\ backup=FALSE
        /\ replies=[i \in 1..2 |-> 0] /\ retiring=0 /\ safe=TRUE

\* Two successive requests to the same peer. The reliable control lane
\* orders a successful fallback announcement before the matching Accept.
\* 1 offer (relay + QUIC backup), 2 accept, 3 reject, 4 remote stop,
\* 5 local stop, 6 fallback, 7 deadline, 8 disconnect, 9 enqueue failure,
\* 10 join stopped workers. Reply codes: 0 none, 1 error, 2 success.
Step(op,id) ==
    LET accept == op=2 /\ pending=id
        finish == op=8 \/ (op \in {4,5} /\ id=active)
        cancel == op \in {1,7,8,9} \/ (op \in {3,4,5} /\ id=pending)
        reply == IF accept THEN 2 ELSE IF pending#0 /\ cancel THEN 1 ELSE 0
        stop == IF op=2 /\ ~accept /\ (id#active \/ Mode="duplicate") THEN id
                ELSE IF op=1 THEN pending+active
                ELSE IF op=5 /\ id \in {pending,active} THEN id
                ELSE IF op=7 THEN pending ELSE 0
    IN /\ issued'=IF op=1 THEN issued+1 ELSE issued
       /\ pending'=IF op=1 THEN issued' ELSE IF reply#0 THEN 0 ELSE pending
       /\ active'=IF accept THEN id ELSE IF op=1 \/ finish THEN 0 ELSE active
       /\ backup'=(op=1 \/ (pending'#0 /\ backup /\ ~(op=6 /\ id=pending)))
       /\ replies'=IF reply=0 THEN replies ELSE [replies EXCEPT ![pending]=@+1]
       /\ retiring'=IF op=10 THEN 0
                    ELSE IF active#0 /\ active'#active THEN retiring+1 ELSE retiring
       /\ safe'=(stop=0 \/ stop#active')
       /\ IF Mode="fixed"
          THEN PrintT(<<issued,pending,active,backup,retiring,op,id,
                        pending',active',backup',retiring',reply,stop>>)
          ELSE TRUE
Expire == pending#0 /\ Step(7,0)
Reap == retiring#0 /\ Step(10,0)
Next == (issued<2 /\ Step(1,0))
     \/ (\E op \in 2..6, id \in 1..issued : Step(op,id))
     \/ Expire \/ Step(8,0) \/ (pending#0 /\ Step(9,0)) \/ Reap
Spec == Init /\ [][Next]_vars /\ WF_vars(Expire) /\ WF_vars(Reap)

NoSelfStop == safe
Exclusive == /\ pending=0 \/ active=0
             /\ pending \in {0,issued} /\ active \in {0,issued}
             /\ backup => pending#0
             /\ retiring + (IF active=0 THEN 0 ELSE 1) <= issued
ExactlyOnce == \A i \in 1..2 : replies[i] = (IF i<=issued /\ i#pending THEN 1 ELSE 0)
\* A request may be superseded. It must receive a result even when a
\* newer request is still pending. Worker exit assumes fair reaping.
Settles == /\ \A i \in 1..2 : (pending=i ~> replies[i]=1)
           /\ (retiring#0 ~> retiring=0)
=========================================================================
