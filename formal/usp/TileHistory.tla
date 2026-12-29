---------------------------- MODULE TileHistory ----------------------------
EXTENDS Naturals, Sequences, FiniteSets, TLC
CONSTANT Mode
\* Tiles 1,2,3 compete for the same two ways. Tile 4 is in a separate set.
\* An entry is <<tile,age>>. The arena holds exactly three equal-sized tiles.
Slots == 1..3
Vacant == <<0,0>>
Empty == [i \in Slots |-> Vacant]
Hit(c,t) == \E i \in Slots : c[i][1]=t
Victim(c,t) == CASE t=4 -> 3
                 [] t#4 -> IF c[1]=Vacant THEN 1 ELSE IF c[2]=Vacant THEN 2
                           ELSE IF c[1][2]>c[2][2] THEN 1 ELSE 2
Insert(c,t) ==
    IF Hit(c,t) THEN c ELSE
    [i \in Slots |-> IF i=Victim(c,t) THEN <<t,1>>
                    ELSE IF c[i]=Vacant \/ c[i][2]=3 THEN Vacant
                    ELSE <<c[i][1],c[i][2]+1>>]

\* Record the first value of every touched slot. In the old log each write
\* consumed one cell. A clone of an empty Vec had zero spare cells.
RECURSIVE Stage(_,_,_,_,_)
Stage(c, batch, saved, room, touched) ==
    IF batch = <<>> THEN [work |-> c, saved |-> saved, touched |-> touched]
    ELSE LET t == Head(batch)
             i == Victim(c,t)
             record == room>0 /\ (Mode="overflow" \/ i \notin saved)
         IN IF Hit(c,t) THEN Stage(c,Tail(batch),saved,room,touched)
            ELSE Stage(Insert(c,t),Tail(batch),IF record THEN saved \cup {i} ELSE saved,
                       IF record THEN room-1 ELSE room, touched \cup {i})
Abort(c,batch,room) ==
    LET s == Stage(c,batch,{},room,{})
    IN [i \in Slots |-> IF i \in (s.touched \ s.saved) THEN s.work[i] ELSE c[i]]

\* The viewer stores <<slot,tile>> in chronological order. An overwritten
\* slot leaves a hole until the physical arena reuses the bytes.
Blank == <<Vacant,Vacant,Vacant>>
Receive(r,t) ==
    LET hot == SelectSeq(r, LAMBDA e: e[1] \in {1,2})
        used == {hot[j][1] : j \in DOMAIN hot}
        way == IF t=4 THEN 3 ELSE IF 1 \notin used THEN 1
               ELSE IF 2 \notin used THEN 2 ELSE Head(hot)[1]
    IN Append([j \in 1..2 |-> IF r[j+1][1]=way THEN Vacant ELSE r[j+1]], <<way,t>>)
Entry(r,i) ==
    LET positions == {j \in DOMAIN r : r[j][1]=i}
    IN IF positions={} THEN Vacant
       ELSE LET j == CHOOSE k \in positions: TRUE IN <<r[j][2],4-j>>

VARIABLES tx, rx, path
View == <<tx,rx>>
vars == <<View,path>>
Init == /\ tx=Empty /\ rx=Blank /\ path=0
\* 1..4 send a tile. 5 reset. 6 clone then abort. 7 repeated hot writes
\* followed by a cold write then abort. 8 abort over any previous contents.
Step(op) ==
    LET batch == CASE op=6 -> <<4>> [] op=7 -> <<1,2,3,4>> [] OTHER -> <<4,2,3>>
        cap == IF Mode="clone" /\ op=6 THEN 0 ELSE Cardinality(Slots)
    IN /\ tx'=CASE op<=4 -> Insert(tx,op) [] op=5 -> Empty
                [] OTHER -> Abort(tx,batch,cap)
       /\ rx'=IF op=5 THEN Blank ELSE IF op<=4 /\ ~Hit(tx,op) THEN Receive(rx,op) ELSE rx
       /\ path'=10*path+op
       /\ IF Mode="fixed" THEN PrintT(<<path',tx'[1][1],tx'[2][1],tx'[3][1]>>)
          ELSE TRUE
Next == \E op \in 1..8 : (op \in {6,7} => tx=Empty) /\ Step(op)
Spec == Init /\ [][Next]_vars
Mirrored == \A i \in Slots: tx[i]=Entry(rx,i)
=============================================================================
