---------------------------- MODULE Desktop ----------------------------
EXTENDS Integers, TLC

\* Finite sender trace. Each row is a reassembled FEC block. A and B are
\* two pixels. The first delta scrolls A to B before patching A. Serial
\* numbers cross zero between 4 and 5. 6 models a decoded video IDR.
\* 7 starts a new resolution. 10 is a fresh, independently decodable
\* recovery frame. Capture labels are opaque equality tokens.
CONSTANT Mode
Keys == {1,5,6,7,10}
Ends == {2,4,5,6,8,9,10}
Capture(i) == <<1,1,2,2,3,4,5,5,6,7>>[i]
Wire(i) == (16777216 - 5 + i) % 16777216
Older(i,j) == (Wire(i) - Wire(j)) % 16777216 >= 8388608
Blank == <<0,0>>
Paint(i,p) ==
    CASE i=1 -> <<1,p[2]>> [] i=2 -> <<p[1],2>>
      [] i=3 -> <<p[1],p[1]>> [] i=4 -> <<3,p[2]>>
      [] i=5 -> <<4,4>> [] i=6 -> <<5,5>>
      [] i=7 -> <<6,p[2]>> [] i=8 -> <<p[1],7>>
      [] i=9 -> <<8,p[2]>> [] i=10 -> <<9,9>>
\* Oracle, independent of the receiver transition rules.
Image(i) ==
    CASE i=0 -> Blank [] i=2 -> <<1,2>> [] i=4 -> <<3,1>>
      [] i=5 -> <<4,4>> [] i=6 -> <<5,5>>
      [] i=8 -> <<6,7>> [] i=9 -> <<8,7>> [] i=10 -> <<9,9>>

VARIABLES next, open, base, work, screen, shown, high, resized, waiting, request
vars == <<next,open,base,work,screen,shown,high,resized,waiting,request>>
Init == /\ next = 0 /\ open = 0 /\ base=FALSE /\ work = Blank /\ screen = Blank
        /\ shown = 0 /\ high = 0 /\ resized=FALSE /\ waiting=FALSE /\ request=FALSE

\* Admission at the head of the reorder queue. A buffered block can
\* reappear at any time. Loss, duplicates and rejection may stutter.
\* 0 = stale, 1 = buffer, 2 = start, 3 = continue, 4 = broken chain.
Decision(i,ts) ==
    IF Mode="rewind" /\ i \in Keys /\ ~resized THEN 2
    ELSE IF next # 0 /\ Older(i,next) THEN 0
    ELSE IF i \in Keys THEN 2
    ELSE IF Mode="orphan" /\ next=0 THEN 2
    ELSE IF next # i THEN 1
    ELSE IF open # 0 THEN IF open=ts THEN 3 ELSE 4
    ELSE IF base THEN 2 ELSE 1

AfterOpen(i) == IF i \in Ends THEN 0 ELSE Capture(i)
AfterBase(i) == i \in Ends \/ (base /\ i \notin Keys)
\* Export the exact admission and successful decode edges for Rust replay.
\* next=0 means no lower bound. Use an out-of-range serial in the export.
Serial(i) == IF i=0 THEN 16777216 ELSE Wire(i)
Export(i,ts,d) ==
    IF Mode="fixed"
    THEN LET accepted == d \in {2,3}
         IN PrintT(<<Serial(next),open,base,Wire(i),ts,i \in Keys,i \in Ends,d,
                     IF accepted THEN Wire(i+1) ELSE Serial(next),
                     IF accepted THEN AfterOpen(i) ELSE IF d=4 THEN 0 ELSE open,
                     IF accepted THEN AfterBase(i) ELSE IF d=4 THEN FALSE ELSE base>>)
    ELSE TRUE

Admit(i) ==
    LET d == Decision(i,Capture(i))
        p == Paint(i, IF d=3 THEN work ELSE IF i \in Keys THEN Blank ELSE screen)
        done == i \in Ends
    IN /\ Export(i,Capture(i),d)
       /\ d \in {2,3}
       /\ next' = i+1
       /\ open' = AfterOpen(i)
       /\ work' = IF done THEN Blank ELSE p
       /\ base' = AfterBase(i)
       /\ screen' = IF done \/ Mode="partial" THEN p ELSE screen
       /\ shown' = IF done THEN i ELSE shown
       /\ high' = IF done /\ i>high THEN i ELSE high
       /\ waiting' = FALSE /\ request' = FALSE
       /\ UNCHANGED resized

Resize == /\ ~resized /\ next # 11 /\ resized'=TRUE /\ next'=7 /\ base'=FALSE
          /\ open'=0 /\ work'=Blank /\ waiting'=TRUE /\ request'=FALSE
          /\ UNCHANGED <<screen,shown,high>>

\* A gap, rejected decode, or incomplete symbol group can time out even
\* when no later block is received. The timeout also abandons staged writes.
Abandon == /\ open'=0 /\ work'=Blank /\ base'=FALSE /\ waiting'=TRUE
           /\ request'=TRUE
           /\ UNCHANGED <<next,screen,shown,high,resized>>
Expire == /\ (open # 0 \/ waiting) /\ Mode # "tail" /\ Abandon
\* An otherwise contiguous continuation carrying a different capture label.
Broken == /\ open # 0
          /\ LET d == Decision(next,99)
             IN /\ Export(next,99,d) /\ d=4
          /\ Abandon
Gap == /\ next # 11 /\ ~waiting /\ waiting'=TRUE
       /\ UNCHANGED <<next,open,base,work,screen,shown,high,resized,request>>
Retry == /\ waiting /\ ~request /\ request'=TRUE
         /\ UNCHANGED <<next,open,base,work,screen,shown,high,resized,waiting>>
LoseRequest == /\ request /\ request'=FALSE
               /\ UNCHANGED <<next,open,base,work,screen,shown,high,resized,waiting>>
Recover == /\ request /\ Admit(10)
Next == (\E i \in 1..9 : (i<7 \/ resized) /\ Admit(i))
        \/ Resize \/ Gap \/ Broken \/ Expire \/ Retry \/ LoseRequest \/ Recover
\* Clocks keep running. If requests are offered infinitely often, a fresh
\* complete response eventually arrives. Safety has no fairness premise.
Spec == Init /\ [][Next]_vars /\ WF_vars(Expire) /\ WF_vars(Retry) /\ SF_vars(Recover)

Complete == screen = Image(shown)
Monotonic == shown = high
Geometry == resized /\ base => shown >= 7
Recovery == (open # 0 \/ waiting) ~> (base /\ open=0 /\ ~waiting)
=========================================================================
