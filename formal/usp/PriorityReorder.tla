----------------------------- MODULE PriorityReorder -----------------------------
EXTENDS Integers, FiniteSets, TLC
CONSTANT Mode
\* Two consecutive 96-packet paced bursts. Urgent seqs 193/194 can
\* overtake either burst, duplicate, or arrive in reverse order across wrap.
\* 5 expires the parked set after bulk has drained, allowing genuine loss.
VARIABLES bulk, received, high, expired, path
View == <<bulk,received,high,expired>>
vars == <<View,path>>
Init == /\ bulk=0 /\ received={} /\ high=0 /\ expired=FALSE /\ path=0
Front(b,r) == IF b<2 \/ 3 \notin r THEN b ELSE IF 4 \in r THEN 4 ELSE 3
Step(op) ==
    LET b == IF op \in {1,2} THEN op ELSE bulk
        r == IF op \in {3,4} THEN received \cup {op} ELSE received
        end == IF 4 \in r THEN 4 ELSE Front(b,r)
        h == CASE Mode="eager" /\ op \in {3,4} -> op
               [] op=5 /\ Mode#"forever" -> end
               [] OTHER -> Front(b,r)
    IN /\ bulk'=b /\ received'=r /\ high'=h /\ expired'=(op=5)
       /\ path'=10*path+op
       /\ IF Mode="fixed" THEN PrintT(<<path',h,Cardinality({i \in r : i>h}),h=4 /\ 3 \notin r>>)
          ELSE TRUE
Next == IF expired THEN Step(5) ELSE
        \E op \in 1..5 : (op<=2 => op=bulk+1) /\ (op=5 => bulk=2) /\ Step(op)
Spec == Init /\ [][Next]_vars
NoFalseLoss == ~expired => high=Front(bulk,received)
Expiry == expired /\ 4 \in received => high=4
=============================================================================
