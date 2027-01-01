----------------------------- MODULE InputFocus -----------------------------
EXTENDS Naturals, TLC
CONSTANT Mode
ExtMode == Mode \in {"extended", "bg_stuck", "evict_stuck", "stale_delta"}
\* One local device and one connected peer. 0 local, 1 physical, 2 viewer
\* (including mobile RemoteWindow), 3 slide. Keyboard passthrough and relative
\* mouse lock (UU-style PointerDelta emulation) belong to the viewer.
VARIABLES focus, kb, lock, key, button, fast, returned, unlocked, delta_ok, path
View == <<focus,kb,lock,key,button,fast,returned,unlocked,delta_ok>>
vars == <<View,path>>
Init == /\ focus=0 /\ kb=FALSE /\ lock=FALSE /\ key=FALSE /\ button=FALSE
        /\ fast=FALSE /\ returned=TRUE /\ unlocked=TRUE /\ delta_ok=TRUE /\ path=0

\* Base ops (1..17, replayed by unbezel-core::input_focus::tlc_input_focus):
\* 1 physical, 2 enable viewer keyboard, 3 pointer only, 4 lock, 5 unlock,
\* 6 promote, 7 demote, 8 sync slide, 9/10 key, 11/12 mouse, 13 explicit
\* focus local, 14 emergency escape, 15 disconnect, 16 heartbeat timeout,
\* 17 demotion after the peer loses physical crossing capability.
\* Extended ops (18..20, verified in Mode="extended" and mobile negative controls):
\* 18 AppDidEnterBackground (mobile background while controlling),
\* 19 ControlBusy eviction from host (peer preemption / host disconnect),
\* 20 RelativePointerDelta (UU-style PointerDelta motion).
Step(op) ==
    LET exit == op \in {13,14,15,16,17,18,19}
                /\ ~(op=13 /\ focus=2 /\ Mode="local")
                /\ ~(op=17 /\ Mode="failed")
        handoff == op \in {6,7}
        unlock == (lock /\ op \in {3,5}) \/ (op \in {18,19} /\ (lock \/ key \/ button))
        clear == exit \/ handoff
        nextFocus == CASE exit -> 0 [] op \in {1,7} -> 1
                       [] op \in {6,8} -> 3 [] op \in 2..4 /\ focus=0 -> 2
                       [] OTHER -> focus
        nextLock == (~clear /\ ~unlock /\ (lock \/ op=4))
        nextKb == (~clear /\ op \notin {3,5} /\ (kb \/ op \in {2,4}))
        nextKey == IF op=18 /\ Mode="bg_stuck" THEN key
                   ELSE (~clear /\ op#17 /\ op \notin {3,5,10} /\ (key \/ op=9))
        nextButton == IF op=18 /\ Mode="bg_stuck" THEN button
                      ELSE (~clear /\ op#17 /\ op#12 /\ (button \/ op=11)
                            /\ (~(lock /\ op \in {3,5}) \/ (op=3 /\ Mode="unlock")))
        nextFast == IF op=19 /\ Mode="evict_stuck" THEN fast
                    ELSE nextFocus >= 2
        deltaValid == (op#20) \/ (focus=1 \/ lock)
    IN /\ focus'=nextFocus
       /\ lock'=nextLock
       /\ kb'=nextKb
       /\ key'=nextKey
       /\ button'=nextButton
       /\ fast'=nextFast
       /\ returned'=(op \notin {13,14,15,16,17,18,19} \/ (nextFocus=0 /\ ~nextFast))
       /\ unlocked'=(~unlock \/ (~nextButton /\ ~nextKey /\ ~nextLock))
       /\ delta_ok'=deltaValid
       /\ path'=IF ExtMode THEN 0 ELSE 18*path+op
       /\ IF Mode="fixed" THEN PrintT(<<path',nextFocus,nextKb,nextLock,nextKey,nextButton>>)
          ELSE IF Mode="extended"
          THEN PrintT(<<focus,kb,lock,key,button,fast,op,
                        nextFocus,nextKb,nextLock,nextKey,nextButton,nextFast>>)
          ELSE TRUE

Next == (focus=0 /\ Step(1))
     \/ (focus#1 /\ \E op \in 2..4 : Step(op))
     \/ (lock /\ Step(5)) \/ (focus=1 /\ Step(6))
     \/ (focus>=2 /\ Step(7)) \/ (focus=2 /\ Step(8))
     \/ ((focus=1 \/ kb) /\ (Step(9) \/ Step(10)))
     \/ (focus#0 /\ \E op \in 11..16 : Step(op))
     \/ (focus>=2 /\ Step(17))
     \/ (ExtMode /\ focus>=2 /\ Step(18))
     \/ (ExtMode /\ focus#0 /\ Step(19))
     \/ (ExtMode /\ ((focus=1 \/ lock) \/ (Mode="stale_delta" /\ focus \in {0,2} /\ ~lock)) /\ Step(20))
Spec == Init /\ [][Next]_vars
LocalWins == returned /\ (focus=0 => ~fast)
UnlockClean == unlocked
Ownership == /\ lock => kb
             /\ kb => focus \in {2,3}
             /\ key => kb \/ focus=1
             /\ button => focus#0
NoStaleDelta == delta_ok
=============================================================================
