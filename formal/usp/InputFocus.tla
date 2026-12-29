----------------------------- MODULE InputFocus -----------------------------
EXTENDS Naturals, TLC
CONSTANT Mode
\* One local device and one connected peer. 0 local, 1 physical, 2 viewer,
\* 3 slide. Keyboard passthrough and relative mouse lock belong to the viewer.
VARIABLES focus, kb, lock, key, button, returned, unlocked, path
View == <<focus,kb,lock,key,button,returned,unlocked>>
vars == <<View,path>>
Init == /\ focus=0 /\ kb=FALSE /\ lock=FALSE /\ key=FALSE /\ button=FALSE
        /\ returned=TRUE /\ unlocked=TRUE /\ path=0

\* 1 physical, 2 enable viewer keyboard, 3 pointer only, 4 lock, 5 unlock,
\* 6 promote, 7 demote, 8 sync slide, 9/10 key, 11/12 mouse, 13 explicit
\* focus local, 14 emergency escape, 15 disconnect, 16 heartbeat timeout,
\* 17 demotion after the peer loses physical crossing capability.
Step(op) ==
    LET exit == op>=13 /\ ~(op=13 /\ focus=2 /\ Mode="local") /\ ~(op=17 /\ Mode="failed")
        handoff == op \in {6,7}
        unlock == lock /\ op \in {3,5}
        clear == exit \/ handoff
    IN /\ focus'=CASE exit -> 0 [] op \in {1,7} -> 1
                     [] op \in {6,8} -> 3 [] op \in 2..4 /\ focus=0 -> 2
                     [] OTHER -> focus
       /\ lock'=(~clear /\ ~unlock /\ (lock \/ op=4))
       /\ kb'=(~clear /\ op \notin {3,5} /\ (kb \/ op \in {2,4}))
       /\ key'=(~clear /\ op#17 /\ op \notin {3,5,10} /\ (key \/ op=9))
       /\ button'=(~clear /\ op#17 /\ op#12 /\ (button \/ op=11)
                    /\ (~unlock \/ (op=3 /\ Mode="unlock")))
       /\ returned'=(op<13 \/ focus'=0)
       /\ unlocked'=(~unlock \/ (~button' /\ ~key'))
       /\ path'=18*path+op
       /\ IF Mode="fixed" THEN PrintT(<<path',focus',kb',lock',key',button'>>) ELSE TRUE

Next == (focus=0 /\ Step(1))
     \/ (focus#1 /\ \E op \in 2..4 : Step(op))
     \/ (lock /\ Step(5)) \/ (focus=1 /\ Step(6))
     \/ (focus>=2 /\ Step(7)) \/ (focus=2 /\ Step(8))
     \/ ((focus=1 \/ kb) /\ (Step(9) \/ Step(10)))
     \/ (focus#0 /\ \E op \in 11..16 : Step(op))
     \/ (focus>=2 /\ Step(17))
Spec == Init /\ [][Next]_vars
LocalWins == returned
UnlockClean == unlocked
Ownership == /\ lock => kb
             /\ kb => focus \in {2,3}
             /\ key => kb \/ focus=1
             /\ button => focus#0
=============================================================================
