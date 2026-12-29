---------------------------- MODULE Ltr ----------------------------
EXTENDS Integers, FiniteSets, TLC
CONSTANT Mode
\* Two reference slots, a promotion every frame, immediate recycling of
\* unacknowledged candidates when full. Logical frames 1..4 map to wire
\* IDs 0xFFFFFF, 0, 1, 2. Limit 0 means unbounded reference age.
VARIABLES n, epoch, pending, confirmed, retained, need, limit, safe, depth, path
View == <<n,epoch,pending,confirmed,retained,need,limit,safe,depth>>
vars == <<View,path>>
Init == /\ n=0 /\ epoch=1 /\ pending={} /\ confirmed={} /\ retained={}
        /\ need=FALSE /\ limit \in {0,2} /\ safe=TRUE /\ depth=0 /\ path=0

Min(s) == CHOOSE x \in s : \A y \in s : x<=y
Max(s) == CHOOSE x \in s : \A y \in s : x>=y
Mask(s) == (IF 1 \in s THEN 1 ELSE 0) + (IF 2 \in s THEN 2 ELSE 0)
         + (IF 3 \in s THEN 4 ELSE 0) + (IF 4 \in s THEN 8 ELSE 0)
\* One hexadecimal digit per operation. VIEW merges equivalent prefixes,
\* but the exact witness of every outgoing edge is exported for Rust.
Record(op,decision) ==
    /\ depth'=depth+1 /\ path'=16*path+op /\ UNCHANGED limit
    /\ IF Mode="fixed"
       THEN PrintT(<<limit,path',Mask(pending'),Mask(confirmed'),need',decision>>)
       ELSE TRUE

\* 1 normal encode, 2 scene cut, 15 encoder emits an unplanned IDR.
Send(op) ==
    LET fid == n+1
        usable == {i \in confirmed : limit=0 \/ fid-i<=limit}
        fallback == need /\ usable={}
        idr == n=0 \/ op#1 \/ fallback
        clear == idr /\ ~( (op=2 /\ Mode="cut")
                          \/ (op=15 /\ Mode="external")
                          \/ (op=1 /\ fallback /\ Mode="fallback") )
        ref == IF need /\ ~idr THEN Max(usable) ELSE 0
        evict == IF Cardinality(pending \cup confirmed)<2 THEN {}
                 ELSE IF pending#{} THEN {Min(pending)} ELSE {Min(confirmed)}
        decision == IF idr THEN 2 ELSE IF ref=0 THEN 1 ELSE 2+ref
    IN /\ n<4 /\ n'=fid /\ need'=FALSE
       /\ epoch'=IF idr THEN fid ELSE epoch
       /\ pending'=IF clear THEN {fid} ELSE (pending \ evict) \cup {fid}
       /\ confirmed'=IF clear THEN {} ELSE confirmed \ evict
       /\ retained'=IF idr THEN {} ELSE retained \ evict
       /\ safe'=(ref=0 \/ (ref \in retained /\ ref>=epoch /\ ref<fid
                            /\ (limit=0 \/ fid-ref<=limit) /\ ref \in confirmed'))
       /\ Record(op,decision)

\* 5..8 acknowledge decode only, 9..12 explicitly acknowledge retention.
Ack(i,explicit) ==
    LET promote == IF explicit \/ Mode="implicit" THEN pending \cap {i} ELSE {}
    IN /\ pending'=pending \ promote /\ confirmed'=confirmed \cup promote
       /\ retained'=IF explicit THEN retained \cup (pending \cap {i}) ELSE retained
       /\ UNCHANGED <<n,epoch,need,safe>> /\ Record(IF explicit THEN 8+i ELSE 4+i,0)

Loss == /\ n>=epoch /\ n \notin confirmed /\ need'=TRUE
        /\ pending'=pending \ {n} /\ UNCHANGED <<n,confirmed,retained,epoch,safe>>
        /\ Record(3,0)
Reset == /\ pending'={} /\ confirmed'={} /\ retained'={} /\ need'=TRUE
         /\ epoch'=n+1 /\ UNCHANGED <<n,safe>> /\ Record(4,0)
Next == /\ depth<7
        /\ ( (\E op \in {1,2,15} : Send(op))
          \/ (\E i \in 1..n, explicit \in BOOLEAN : Ack(i,explicit))
          \/ Loss \/ Reset )
Spec == Init /\ [][Next]_vars
Current == \A i \in pending \cup confirmed : i>=epoch
Explicit == confirmed \subseteq retained
Protected == safe
Capacity == Cardinality(pending \cup confirmed)<=2 /\ pending \cap confirmed={}
====================================================================
