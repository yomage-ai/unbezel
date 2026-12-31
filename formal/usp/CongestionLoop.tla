----------------------------- MODULE CongestionLoop -----------------------------
EXTENDS Integers, FiniteSets, TLC
CONSTANT Mode
\* 500 ms feedback epochs, rate in kbit/s. Configure beta=1/2, no delivery
\* anchor and 300 kbit/s additive probing. Pacer is 1.25x the media rate.
\* 1 clean, 2 sender backlog, 3 WAN bottleneck, 4 both, 5 link stabilizes.
VARIABLES rate, stable, healthy, responds, path
View == <<rate,stable,healthy,responds>>
vars == <<View,path>>
Init == /\ rate=3200 /\ stable=FALSE /\ healthy=TRUE /\ responds=TRUE /\ path=0
Min(a,b) == IF a<b THEN a ELSE b
Max(a,b) == IF a>b THEN a ELSE b
Pacer(r) == (r*5) \div 4
Cap(r) == IF Mode="fixedCap" THEN 65536 ELSE Min(65536,Max(4096,(Pacer(r)*10) \div 8))
Step(op) ==
    LET local == op \in {2,4}
        wan == op \in {3,4}
        cut == (wan /\ Mode#"blind") \/ (local /\ Mode="poison")
        r == CASE op=5 -> rate
               [] cut -> Max(2000,rate \div 2)
               [] Mode="stuck" /\ rate=2000 -> rate
               [] OTHER -> Min(3200,rate+300)
    IN /\ rate'=r /\ stable'=(stable \/ op=5)
       /\ healthy'=(wan \/ r>=rate)
       /\ responds'=(~wan \/ rate=2000 \/ r<rate)
       /\ path'=10*path+op
       /\ IF Mode="fixed" THEN PrintT(<<path',r,Pacer(r),Cap(r),wan>>) ELSE TRUE
Clean == Step(1)
Heal == ~stable /\ Step(5)
Next == Clean \/ Step(2) \/ Heal \/ (~stable /\ (Step(3) \/ Step(4)))
Spec == Init /\ [][Next]_vars /\ WF_vars(Heal) /\ WF_vars(Clean)
BoundedQueue == Cap(rate)*8 <= Pacer(rate)*14
LocalOnly == healthy
Responds == responds
Recovery == <>[](rate=3200)
=============================================================================
