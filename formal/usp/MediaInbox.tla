--------------------------- MODULE MediaInbox ---------------------------
EXTENDS Naturals, TLC
CONSTANT Mode
VARIABLES epoch, active, closed, count, valid
vars == <<epoch,active,closed,count,valid>>
Init == /\ epoch=0 /\ active=FALSE /\ closed=FALSE /\ count=0 /\ valid=TRUE

\* Readers may still be running after replacement. A timed read models
\* the decision under the mutex, including each wake from the condition.
\* Operations: activate, deliver, deactivate, try, timed, permanent close.
\* Read result: 0 empty, 1 closed, 2 packet.
Step(op, reader) ==
    LET owns == active /\ ~closed /\ reader=epoch
        read == op \in {4,5}
        early == (op=4 /\ Mode="try") \/ (op=5 /\ Mode="timed")
        take == read /\ count>0 /\ (early \/ owns)
        reset == op \in {1,6} \/ (op=3 /\ owns)
        result == IF take THEN 2 ELSE IF read /\ ~owns THEN 1 ELSE 0
    IN /\ op=1 => epoch<2
       /\ op=2 => count<2
       /\ epoch'=IF op=1 THEN epoch+1 ELSE epoch
       /\ closed'=(closed \/ op=6)
       /\ active'=IF op=1 THEN ~closed ELSE active /\ ~reset
       /\ count'=IF reset THEN 0 ELSE IF take THEN count-1
                 ELSE IF op=2 /\ active THEN count+1 ELSE count
       /\ valid'=(~read \/ owns \/ (result=1 /\ count'=count))
       /\ IF Mode="fixed"
          THEN PrintT(<<epoch,active,closed,count,op,reader,epoch',active',closed',count',result>>)
          ELSE TRUE

Next == (\E op \in {1,2,6} : Step(op,0))
     \/ (\E op \in {3,4,5}, reader \in 1..epoch : Step(op,reader))
Spec == Init /\ [][Next]_vars
OnlyCurrent == valid
Isolation == /\ closed => ~active
             /\ ~active => count=0
             /\ count \in 0..2
=========================================================================
