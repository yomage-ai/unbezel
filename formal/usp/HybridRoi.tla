----------------------------- MODULE HybridRoi -----------------------------
EXTENDS Integers, FiniteSets, TLC
CONSTANT Mode
\* 1/2: stage left/right for frames 1/2. 3: explicit clear for frame 3.
\* 4..6: publish any newer frame (a gap invalidates the sharp base).
\* 7: delayed clear for frame 0. 8: materialize deferred video for a desktop delta.
\* 9: only one of two announced regions arrives for the next frame.
\* Pixel values are frame identities. The oracle composites eagerly at presentation.
VARIABLES fid, staged, short, active, sharp, pending, base, visible, wanted, path
View == <<fid,staged,short,active,sharp,pending,base,visible,wanted>>
vars == <<View,path>>
Init == /\ fid=0 /\ staged={} /\ short={} /\ active=0 /\ sharp=TRUE /\ pending=FALSE
        /\ base = <<0,0>> /\ visible=base /\ wanted=0 /\ path=0
Paint(canvas,mask,n) == [i \in 1..2 |-> IF mask=0 \/ mask=i THEN n ELSE canvas[i]]
Step(op) ==
    LET video == op \in 4..6
        n == IF video THEN op-3 ELSE fid
        region == n \in {1,2} /\ n \in staged
        joined == region /\ sharp /\ n=fid+1
        \* Painting only one of them would leave old pixels under the other.
        ok == joined /\ n \notin short
        half == op=9 /\ fid<2
        target == IF ok THEN n ELSE 0
        newMask == CASE Mode="early" /\ op \in {1,2} -> op
                     [] Mode="late" /\ op=7 -> 0
                     [] ~video -> active
                     [] Mode="sticky" /\ ~region -> active
                     [] Mode="gap" /\ region /\ sharp -> n
                     [] Mode="partial" /\ joined -> n
                     [] OTHER -> target
        change == video /\ active#0 /\ newMask#0 /\ newMask#active
        flush == pending /\ (op=8 \/ (change /\ Mode#"switch"))
    IN /\ fid'=n
       /\ staged'=IF video THEN {i \in staged : i>n}
                   ELSE IF half THEN staged \cup {fid+1}
                   ELSE IF op \in 1..3 /\ op>fid THEN staged \cup {op} ELSE staged
       /\ short'=IF video THEN {i \in short : i>n}
                  ELSE IF half THEN short \cup {fid+1}
                  ELSE IF op \in 1..3 THEN short \ {op} ELSE short
       /\ wanted'=IF video THEN target ELSE wanted
       /\ active'=newMask
       /\ sharp'=IF video THEN newMask#0 ELSE sharp
       /\ pending'=(video \/ (pending /\ op#8))
       /\ base'=IF flush THEN Paint(base,active,fid) ELSE base
       /\ visible'=IF video THEN Paint(visible,target,n) ELSE visible
       /\ path'=10*path+op
       /\ IF Mode="fixed" THEN PrintT(<<path',active',sharp',pending',base'[1],base'[2],visible'[1],visible'[2]>>)
          ELSE TRUE
Next == \E op \in 1..9 : (op \in 4..6 => op-3>fid) /\ Step(op)
Spec == Init /\ [][Next]_vars
FrameBound == active=wanted
Canvas == active#wanted \/ (IF pending THEN Paint(base,active,fid) ELSE base)=visible
=============================================================================
