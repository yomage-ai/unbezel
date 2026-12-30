------------------------------- MODULE Settle -------------------------------
EXTENDS Naturals, FiniteSets, TLC
CONSTANT Mode
\* Two tiles, a two-tick debounce and a budget of one stationary repair.
\* 'lossy' observes pixels at the viewer. 'pending' belongs to the sender.
Tiles == {1,2}
Mask(s) == (IF 1 \in s THEN 1 ELSE 0)+(IF 2 \in s THEN 2 ELSE 0)
VARIABLES pending, ready, lossy, copied, stable, staleBlit, path
View == <<pending,ready,lossy,copied,stable,staleBlit>>
vars == <<View,path>>
Init == /\ pending={} /\ ready={} /\ lossy={} /\ path=0
        /\ copied=FALSE /\ stable=FALSE /\ staleBlit=FALSE

\* 1 full video, 2/3 single-pixel edit (sparse typing), 4 move left to right,
\* 5 video patch on left, 6 idle, 7 backpressure, 8 regional motion routed to
\* a full-size hardware encoder, 9 heavy motion and network stabilize (sparse
\* typing on tile 1 may continue indefinitely).
Step(op) ==
    LET video == op \in {1,5,8}
        covered == IF op=5 THEN {1} ELSE Tiles
        marked == IF op=8 /\ Mode="region" THEN {1} ELSE covered
        edit == IF op \in {2,3} THEN {op-1} ELSE {}
        move == op=4
        blit == (move /\ (1 \notin pending \/ Mode="blit"))
                \/ (Mode="stale" /\ copied /\ edit#{})
        nowDirty == edit \cup (IF move /\ ~blit THEN {2} ELSE {})
        classify == op \in {2,3,4,6}
        defer == blit \/ (Mode="starve" /\ nowDirty#{})
        cleanPending == pending \ nowDirty
        cleanReady == ready \ nowDirty
        repair == IF ~classify \/ defer \/ cleanReady={} THEN {}
                  ELSE IF 1 \in cleanReady THEN {1} ELSE {2}
        full == IF Mode="tight" THEN nowDirty \ edit ELSE nowDirty
        damage == IF blit /\ 1 \in lossy THEN {2} ELSE {}
    IN /\ pending'=(IF video THEN pending \cup marked ELSE cleanPending \ repair)
       /\ ready'=CASE video -> ready \ marked
                   [] classify /\ defer -> {}
                   [] classify -> cleanPending \ repair
                   [] OTHER -> ready
       /\ lossy'=(IF video THEN lossy \cup covered ELSE (lossy \ (full \cup repair)) \cup damage)
       /\ copied'=(copied \/ move)
       /\ staleBlit'=(blit /\ ~move)
       /\ stable'=(stable \/ op=9)
       /\ path'=10*path+op
       /\ IF Mode="fixed" THEN PrintT(<<path',Mask(pending'),Mask(lossy'),Mask(repair),blit>>)
          ELSE TRUE
Typing == Step(2)
Idle == Step(6)
Heal == ~stable /\ Step(9)
Next == Idle \/ Typing \/ Heal \/ (~stable /\ \E op \in {1,3,4,5,7,8} :
    /\ (op=4 => ~copied /\ 2 \notin pending)
    /\ (op=8 => pending={} /\ ~copied)
    /\ Step(op))
Spec == Init /\ [][Next]_vars /\ WF_vars(Heal) /\ WF_vars(Idle)
Tracked == lossy \subseteq pending
CurrentMove == ~staleBlit
Queue == ready \subseteq pending
Recovery == <>[](lossy={} /\ pending={})
=============================================================================
