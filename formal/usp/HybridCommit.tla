---------------------------- MODULE HybridCommit ----------------------------
EXTENDS Naturals, TLC
CONSTANT Mode
\* Two distinct complete images. Initial 1 is a committed CPU desktop (path 1)
\* or a decoded GPU IDR (path 2). 0 means the sender owes a full keyframe.
\* A missing symbol is observable. Until recovery, later dependent frames
\* cannot be applied even if locally sent. 'stable' ends motion and faults.
VARIABLES source, base, screen, gpu, gap, frozen, retry, stable, path
View == <<source,base,screen,gpu,gap,frozen,retry,stable>>
vars == <<View,path>>
Init == /\ source=1 /\ base=1 /\ screen=1 /\ gpu \in BOOLEAN
        /\ gap=FALSE /\ frozen=0 /\ retry=FALSE /\ stable=FALSE /\ path=IF gpu THEN 2 ELSE 1

\* 1/2 capture, 3/4 capture with full WAN queue, 5 local failure after
\* one packet, 6 loss of the tail, 7 request keyframe, 8 idle, 9 stabilize.
Step(op) ==
    LET busy == op \in {3,4}
        attempt == op \in 1..6 \/ (op=8 /\ (retry \/ base=0))
        image == CASE op \in {1,3} -> 1 [] op \in {2,4} -> 2
                   [] op \in {5,6} -> IF base=1 THEN 2 ELSE 1
                   [] OTHER -> source
        prime == gpu /\ attempt /\ ((Mode="gpu" /\ ~busy) \/ (Mode="busy" /\ busy))
        key == base=0 \/ gpu
        emit == attempt /\ ~busy /\ ~prime /\ (key \/ image#base)
        complete == emit /\ op \notin {5,6}
        publish == complete /\ (~gap \/ key)
        repaired == complete /\ key
    IN /\ source'=image
       /\ base'=IF op \in {5,7} THEN 0 ELSE IF emit \/ prime THEN image ELSE base
       /\ screen'=IF publish THEN image ELSE screen
       /\ gap'=(op \in {5,6} \/ (gap /\ ~repaired))
       /\ frozen'=IF op \in {5,6} /\ ~gap THEN screen ELSE IF repaired THEN 0 ELSE frozen
       /\ gpu'=(gpu /\ ~emit /\ ~prime /\ op#7)
       /\ retry'=IF busy THEN Mode#"skip" ELSE IF op=9 THEN retry ELSE FALSE
       /\ stable'=(stable \/ op=9)
       /\ path'=10*path+op
       /\ IF Mode="fixed"
          THEN PrintT(<<path',source',base',screen',gpu',retry',emit,key /\ emit,publish>>)
          ELSE TRUE

Heal == ~stable /\ Step(9)
Request == gap /\ base#0 /\ Step(7)
Idle == Step(8)
Next == Heal \/ Request \/ Idle
     \/ (~stable /\ \E op \in 1..6 :
             /\ (op \in {3,4} => base#0)
             /\ (op \in {5,6} => ~gpu)
             /\ Step(op))
Spec == Init /\ [][Next]_vars /\ WF_vars(Heal) /\ WF_vars(Request) /\ WF_vars(Idle)
Aligned == ~gap /\ base#0 => base=screen
Frozen == gap => screen=frozen
Recovery == <>[](screen=source /\ base=source /\ ~gap /\ ~retry)
=============================================================================
