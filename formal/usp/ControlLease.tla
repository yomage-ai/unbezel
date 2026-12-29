---------------------------- MODULE ControlLease ----------------------------
EXTENDS Naturals, TLC
CONSTANT Mode
Peers == 1..2
\* Two generations per connection, in serial order (Rust crosses u32 wrap).
\* The reliable lane and entry warp can arrive in either order. Ordinary
\* events have no serial, so model them only after a generation is observed.
VARIABLES shared, high, active, owner, label, key, button, grant, input, continuity, path
View == <<shared,high,active,owner,label,key,button,grant,input,continuity>>
vars == <<View,path>>
Init == /\ shared \in BOOLEAN /\ high=[p \in Peers |-> 0] /\ active={}
        /\ owner=0 /\ label=0 /\ key=FALSE /\ button=FALSE
        /\ grant=TRUE /\ input=TRUE /\ continuity=TRUE /\ path=0

\* 1,2 reliable entry, 3,4 warp, 5,6 leave, 7,8 key down/up, 9,10
\* button down/up, 11 delta, 12 release inputs, 13 local revoke,
\* 14 heartbeat silence with held inputs, 15 shared lease idle timeout.
\* The two timeout actions are global and use path digits 27 and 28.
Step(p,op) ==
    LET gen == 1 + ((op-1) % 2)
        fresh == op<=4 /\ gen>high[p]
        leave == op \in {5,6} /\ gen>=high[p]
        available == ~shared \/ owner \in {0,p}
        echo == Mode="echo" /\ op<=2 /\ p \in active
        down == (Mode="key" /\ op=7) \/ (Mode="button" /\ op=9)
        motion == Mode="motion" /\ op=11 /\ p \in active
        take == available /\ (fresh \/ echo \/ down \/ motion)
        clear == op=12 /\ owner=p
        drop == op>=13 \/ (leave /\ owner=p) \/ (clear /\ Mode="handoff")
        inject == op \in 7..11 /\ (owner=p \/ take)
        reset == drop \/ clear \/ (take /\ owner#p)
        retire == IF (drop \/ (take /\ owner#p)) /\ (shared \/ Mode \notin {"echo","motion"})
                  THEN {owner} ELSE {}
        removed == IF leave THEN {p} ELSE retire
        entered == IF fresh /\ (available \/ Mode="busy") THEN {p} ELSE {}
    IN /\ UNCHANGED shared
       /\ high'=IF fresh \/ leave THEN [high EXCEPT ![p]=gen] ELSE high
       /\ owner'=IF drop THEN 0 ELSE IF take THEN p ELSE owner
       /\ label'=IF drop /\ ~(op=14 /\ Mode="timeout") THEN 0 ELSE IF take THEN p ELSE label
       /\ active'=(active \ removed) \cup entered
       /\ key'=IF inject /\ op \in {7,8} THEN op=7 ELSE key /\ ~reset
       /\ button'=IF inject /\ op \in {9,10} THEN op=9 ELSE button /\ ~reset
       /\ grant'=(owner'=0 \/ owner'=owner \/ (fresh /\ available))
       /\ input'=(~inject \/ owner=p)
       /\ continuity'=(op#12 \/ owner'=owner)
       /\ path'=32*path + (IF op>=14 THEN 13 ELSE 13*(p-1)) + op
       /\ IF Mode="fixed"
          THEN PrintT(<<shared,path',owner',key',button',fresh /\ available,inject /\ op=11,
                        1 \in active' \/ high'[1]=0,2 \in active' \/ high'[2]=0>>)
          ELSE TRUE

Next == (\E p \in Peers : \E op \in 1..(IF high[p]=0 THEN 6 ELSE 12) : Step(p,op))
     \/ Step(1,13)
     \/ (owner#0 /\ IF key \/ button THEN Step(1,14) ELSE FALSE)
     \/ (shared /\ owner#0 /\ Step(1,15))
Spec == Init /\ [][Next]_vars
FreshGrant == grant
OnlyHolder == input
Handoff == continuity
Exclusive == /\ owner=0 => ~key /\ ~button
             /\ owner#0 => owner \in active /\ high[owner]>0
             /\ shared => active \subseteq {owner}
Metadata == label=owner
=============================================================================
