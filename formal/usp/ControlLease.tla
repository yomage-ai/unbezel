---------------------------- MODULE ControlLease ----------------------------
EXTENDS Naturals, TLC
CONSTANT Mode
Peers == 1..2
ExtMode == Mode \in {"extended", "bad_text", "no_evict", "ping_pong", "revoke_leak"}
\* Two generations per connection, in serial order (Rust crosses u32 wrap).
\* The reliable lane and entry warp can arrive in either order. Ordinary
\* events have no serial, so model them only after a generation is observed.
\* Extended mode adds Personal-mode preemption eviction (`ControlBusy` clearing
\* remote local capture and blocking ping-pong), lease-gated `InputText`, and
\* synchronous lease release on permission revocation.
VARIABLES shared, high, active, owner, label, key, button,
          captured, evicted, perm,
          grant, input, continuity, evict_ok, ping_pong_ok, revoke_ok, path
View == <<shared,high,active,owner,label,key,button,
          captured,evicted,perm,
          grant,input,continuity,evict_ok,ping_pong_ok,revoke_ok>>
vars == <<View,path>>
Init == /\ shared \in BOOLEAN /\ high=[p \in Peers |-> 0] /\ active={}
        /\ owner=0 /\ label=0 /\ key=FALSE /\ button=FALSE
        /\ captured=[p \in Peers |-> FALSE] /\ evicted={} /\ perm=TRUE
        /\ grant=TRUE /\ input=TRUE /\ continuity=TRUE
        /\ evict_ok=TRUE /\ ping_pong_ok=TRUE /\ revoke_ok=TRUE /\ path=0

\* Base ops (1..15, replayed by focus_contract::tlc_control_lease in Mode="fixed"):
\* 1,2 reliable entry, 3,4 warp, 5,6 leave, 7,8 key down/up, 9,10
\* button down/up, 11 delta, 12 release inputs, 13 local revoke,
\* 14 heartbeat silence with held inputs, 15 shared lease idle timeout.
\* Extended ops (16..19, verified in Mode="extended" and new negative controls):
\* 16,17 lease-gated InputText (gen 1 / gen 2), 18 RevokePermission,
\* 19 RegrantPermission.
Step(p,op) ==
    LET gen == IF op \in {16,17} THEN op - 15 ELSE 1 + ((op-1) % 2)
        fresh == perm /\ op<=4 /\ gen>high[p]
        leave == op \in {5,6} /\ gen>=high[p]
        available == perm /\ (~shared \/ owner \in {0,p})
        echo == Mode="echo" /\ op<=2 /\ p \in active
        down == (Mode="key" /\ op=7) \/ (Mode="button" /\ op=9)
        motion == Mode="motion" /\ op=11 /\ p \in active
        isText == op \in {16,17}
        textValid == perm /\ isText /\ owner=p /\ p \in active /\ gen=high[p]
        badText == Mode="bad_text" /\ isText /\ perm /\ ~(owner=p /\ p \in active /\ gen=high[p])
        pingPong == Mode="ping_pong" /\ ~shared /\ p \in evicted /\ owner#0 /\ owner#p
                    /\ op \in {1,2} /\ ~fresh
        take == available /\ (fresh \/ echo \/ down \/ motion \/ badText \/ pingPong)
        clear == op=12 /\ owner=p
        revokePerm == op=18 /\ perm
        regrantPerm == op=19 /\ ~perm
        drop == op \in {13,14,15}
                \/ (revokePerm /\ Mode#"revoke_leak")
                \/ (leave /\ owner=p)
                \/ (clear /\ Mode="handoff")
        inject == (op \in 7..11 /\ (owner=p \/ take) /\ perm) \/ textValid \/ badText
        preempt == ~shared /\ take /\ owner#0 /\ owner#p
        reset == drop \/ clear \/ (take /\ owner#p)
        retire == IF (drop \/ (take /\ owner#p)) /\ (shared \/ Mode \notin {"echo","motion"})
                  THEN {owner} ELSE {}
        removed == IF leave THEN {p} ELSE retire
        entered == IF (fresh \/ pingPong) /\ (available \/ Mode="busy") THEN {p} ELSE {}
        nextOwner == IF drop THEN 0 ELSE IF take THEN p ELSE owner
        nextPerm == IF revokePerm THEN FALSE ELSE IF regrantPerm THEN TRUE ELSE perm
        nextCaptured ==
            IF preempt /\ Mode="no_evict" THEN [captured EXCEPT ![p]=TRUE]
            ELSE IF revokePerm /\ Mode="revoke_leak" THEN captured
            ELSE [q \in Peers |-> q=nextOwner]
        nextEvicted ==
            IF ~ExtMode THEN {}
            ELSE IF preempt THEN (evicted \cup {owner}) \ {p}
            ELSE IF drop THEN {}
            ELSE IF fresh /\ available THEN evicted \ {p}
            ELSE evicted
        nextKey == IF inject /\ op \in {7,8} THEN op=7 ELSE key /\ ~reset
        nextButton == IF inject /\ op \in {9,10} THEN op=9 ELSE button /\ ~reset
    IN /\ UNCHANGED shared
       /\ high'=IF fresh \/ leave THEN [high EXCEPT ![p]=gen] ELSE high
       /\ owner'=nextOwner
       /\ label'=IF drop /\ ~(op=14 /\ Mode="timeout") THEN 0 ELSE IF take THEN p ELSE label
       /\ active'=(active \ removed) \cup entered
       /\ key'=nextKey
       /\ button'=nextButton
       /\ captured'=nextCaptured
       /\ evicted'=nextEvicted
       /\ perm'=nextPerm
       /\ grant'=((nextOwner=0 \/ nextOwner=owner \/ (fresh /\ available) \/ pingPong) /\ ~badText)
       /\ input'=(~inject \/ owner=p)
       /\ continuity'=(op#12 \/ nextOwner=owner)
       /\ evict_ok'=(~preempt \/ ~nextCaptured[owner])
       /\ ping_pong_ok'=~pingPong
       /\ revoke_ok'=(nextPerm \/ (nextOwner=0 /\ ~nextKey /\ ~nextButton
                                   /\ \A q \in Peers : ~nextCaptured[q]))
       /\ path'=IF ExtMode THEN 0
                ELSE 32*path + (IF op>=14 THEN 13 ELSE 13*(p-1)) + op
       /\ IF Mode="fixed"
          THEN PrintT(<<shared,path',nextOwner,nextKey,nextButton,fresh /\ available,
                        inject /\ op=11,1 \in active' \/ high'[1]=0,2 \in active' \/ high'[2]=0>>)
          ELSE IF Mode="extended"
          THEN PrintT(<<shared,high[1],high[2],1 \in active,2 \in active,
                        1 \in evicted,2 \in evicted,owner,key,button,perm,p,op,
                        nextOwner,nextKey,nextButton,nextPerm,1 \in evicted',2 \in evicted'>>)
          ELSE TRUE

Next == (\E p \in Peers : \E op \in 1..(IF high[p]=0 THEN 6 ELSE 12) : Step(p,op))
     \/ Step(1,13)
     \/ (owner#0 /\ IF key \/ button THEN Step(1,14) ELSE FALSE)
     \/ (shared /\ owner#0 /\ Step(1,15))
     \/ (ExtMode /\ \E p \in Peers : \E op \in {16,17} : high[p]>0 /\ Step(p,op))
     \/ (ExtMode /\ perm /\ Step(1,18))
     \/ (ExtMode /\ ~perm /\ Step(1,19))
Spec == Init /\ [][Next]_vars
FreshGrant == grant
OnlyHolder == input
Handoff == continuity
Exclusive == /\ owner=0 => ~key /\ ~button
             /\ owner#0 => owner \in active /\ high[owner]>0
             /\ shared => active \subseteq {owner}
Metadata == label=owner
EvictionDelivered == evict_ok /\ (\A q \in Peers : captured[q] => q=owner)
NoPingPong == ping_pong_ok
RevokeClearsLease == revoke_ok
=============================================================================
