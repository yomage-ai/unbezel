------------------------------ MODULE Resolution ------------------------------
EXTENDS Naturals, TLC
CONSTANT Mode
\* Versions 1..3 precede the same visual frame, version 4 follows it.
\* Sizes 0,1,2 stand for 64x64, 128x96 and 96x64. Version 1 only changes DPI.
Size == <<0,1,1,2>>
Dpi == <<125,150,200,175>>
Frame(i) == IF i=0 THEN 0 ELSE IF i=4 THEN 2 ELSE 1
VARIABLES latest, accepted, size, scale, changes, cachedDpi, path
View == <<latest,accepted,size,scale,changes,cachedDpi>>
vars == <<View,path>>
Init == /\ latest=0 /\ accepted=0 /\ size=0 /\ scale=100 /\ changes=0 /\ cachedDpi=100 /\ path=0

Deliver(i) ==
    LET older == Frame(i)<Frame(accepted)
        tied == Frame(i)=Frame(accepted) /\ i<=accepted
        same == Size[i]=size
        take == ~older /\ (~tied \/ (Mode="size" /\ ~same) \/ (Mode="dpi" /\ same))
        update == take /\ (~same \/ (Mode#"scale" /\ scale#Dpi[i]))
    IN /\ latest'=IF i>latest THEN i ELSE latest
       /\ accepted'=IF take THEN i ELSE accepted
       /\ size'=IF take THEN Size[i] ELSE size
       /\ scale'=IF take THEN Dpi[i] ELSE scale
       /\ changes'=IF update THEN changes+1 ELSE changes
       \* A viewer starts with one clean image. No more media arrives.
       \* Once pixel dimensions change, that image can no longer be reused.
       /\ cachedDpi'=IF take /\ ~same THEN 0
                      ELSE IF update /\ cachedDpi#0 /\ Mode#"idle" THEN Dpi[i]
                      ELSE cachedDpi
       /\ path'=5*path+i
       /\ IF Mode="fixed" THEN PrintT(<<path',size',scale',changes',cachedDpi'>>) ELSE TRUE
Next == \E i \in 1..4 : Deliver(i)
Spec == Init /\ [][Next]_vars
Current == latest=0 \/ (size=Size[latest] /\ scale=Dpi[latest])
Visible == latest=0 \/ changes>0
Idle == cachedDpi=(IF latest<=1 THEN scale ELSE 0)
==============================================================================
