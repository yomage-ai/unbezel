---------------------------- MODULE Feedback ----------------------------
EXTENDS Integers, TLC
CONSTANT Mode
\* One forward jump after the first packet. Count finalized positions
\* against a reference interval of unwrapped sequence numbers.
VARIABLES w,step,limit
vars == <<w,step,limit>>
Start == 65534
Wire == (Start+step) % 65536
Jump == (Wire-Start) % 65536
Past == IF Jump>w+1 THEN Jump-w-1 ELSE 0
PerPacket == IF Past>256 THEN 256 ELSE Past
Bulk == IF Mode="truncate" \/ Past<=256 THEN 0 ELSE Past-256
Lost == PerPacket+Bulk
Delivered == IF Jump>w THEN 1 ELSE 0
Expected == IF Start+step-w>Start THEN Start+step-w-Start ELSE 0
\* Under loss, a hard cap of zero must still allow a valid recommendation.
Lower == IF Lost=0 \/ (Mode # "disabled" /\ limit=0) THEN 0 ELSE 1
Init == /\ w \in {0,8,32,96}
        /\ step \in {1,2,w+1,w+2,64,127,128,129,256+w+1,256+w+2,1000,32767}
        /\ limit \in {0,1,64}
Next == UNCHANGED vars
Spec == Init /\ [][Next]_vars
Conservation == Delivered+Lost=Expected
ValidRange == Lower<=limit
Export == IF Mode="fixed" THEN PrintT(<<w,step,limit,Delivered,Lost>>) ELSE TRUE
========================================================================
