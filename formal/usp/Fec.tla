------------------------------ MODULE Fec ------------------------------
EXTENDS Integers, FiniteSets, TLC
CONSTANT Mode

\* A block has two input slices. MTU payload is 64, of which 2 bytes
\* carry valid_len unless there is only one uncoded source symbol.
VARIABLES a,b,m,seen,emitted
vars == <<a,b,m,seen,emitted>>
Sizes == {0,1,62,63,64,65}
Chunks(n) == (n+61) \div 62
Single == (a=0 \/ b=0) /\ a+b<=64 /\ m=0
Raw == Mode # "prefix" /\ Single
K == IF Raw THEN 1 ELSE Chunks(a)+Chunks(b)
FirstSlice == IF Mode="hole" /\ a=0 THEN 1 ELSE 0
\* The decoder derives framing solely from K and M. A prefix mismatch
\* changes the number of delivered bytes, even if none were lost.
DeliveredBytes == a+b + (IF ~Raw /\ K=1 /\ m=0 THEN 2 ELSE 0)
Count == Cardinality(seen)
Missing == (0..(K-1)) \ seen
\* The old decoder stopped counting when the erasure scratch filled.
Reported == IF Mode="count" /\ Cardinality(Missing)>m
            THEN CHOOSE n \in 0..K :
                /\ n+m \in Missing
                /\ Cardinality(Missing \cap (0..(n+m)))=m+1
            ELSE K-Cardinality(Missing) + Cardinality(seen \ (0..(K-1)))

Init == /\ a \in Sizes /\ b \in Sizes /\ a+b>0 /\ m \in 0..2
        /\ seen={} /\ emitted=0
Receive(i) == /\ seen'=seen \cup {i}
              /\ emitted'=IF Count<K /\ Cardinality(seen')=K THEN emitted+1 ELSE emitted
              /\ UNCHANGED <<a,b,m>>
Next == \E i \in 0..(K+m-1) : Receive(i)
Spec == Init /\ [][Next]_vars

Framing == DeliveredBytes=a+b /\ ((K=1 /\ m=0) <=> Raw)
Start == FirstSlice=0
Accounting == Count<K => Reported=Count
Once == emitted=(IF Count>=K THEN 1 ELSE 0)
RECURSIVE Mask(_)
Mask(s) == IF s={} THEN 0 ELSE LET i == CHOOSE j \in s : TRUE
                               IN 2^i + Mask(s \ {i})
\* Print each reachable mask, including supersets after first recovery.
Export == IF Mode="fixed" THEN PrintT(<<a,b,m,Mask(seen),K,emitted>>) ELSE TRUE
========================================================================
