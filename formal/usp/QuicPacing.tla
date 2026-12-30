----------------------------- MODULE QuicPacing -----------------------------
EXTENDS Naturals, TLC
CONSTANT Mode
\* Paced QUIC datagram transport with a 4-packet priority TX queue, a 3-packet
\* QUIC datagram send buffer (silent oldest-first eviction on overflow), WAN
\* queue-depth backpressure at >= 2 queued packets, and a 2-packet settle cap.
QuicCap == 3
QueueCap == 4
Backpressure == 2
SettleBudget == 2

VARIABLES txq, qbuf, settle, evicted, overflow, oversize, stable, path
View == <<txq, qbuf, settle, evicted, overflow, oversize, stable>>
vars == <<View, path>>
Init == /\ txq = 0 /\ qbuf = 0 /\ settle = 0
        /\ evicted = FALSE /\ overflow = FALSE /\ oversize = FALSE
        /\ stable = FALSE /\ path = 0

Min(a, b) == IF a <= b THEN a ELSE b

\* 1 delta frame (2 pkts), 2 keyframe (4 pkts, > QuicCap), 3 settle tick,
\* 4 TX worker pace step, 5 QUIC wire drain, 6 arm settle work (3 pkts),
\* 7 link & scene stabilize (no new frames or settle arms).
Step(op) ==
    LET reportedQ == IF Mode = "blind" THEN 0 ELSE txq
        deferDelta == op = 1 /\ reportedQ >= Backpressure
        deferSettle == op = 3 /\ reportedQ >= Backpressure
        settleN == IF op # 3 \/ deferSettle \/ settle = 0 THEN 0
                   ELSE IF Mode = "oversize" THEN settle
                   ELSE Min(settle, SettleBudget)
        addPkts == CASE op = 1 /\ ~deferDelta -> 2
                     [] op = 2 -> 4
                     [] op = 3 -> settleN
                     [] OTHER -> 0
        direct == Mode = "unpaced" /\ addPkts > 0
        canPump == op = 4 /\ txq > 0 /\ (Mode = "headroom" \/ qbuf < QuicCap)
        pumpEvict == canPump /\ qbuf >= QuicCap
        directEvict == direct /\ qbuf + addPkts > QuicCap
        qOverflow == ~direct /\ addPkts > 0 /\ txq + addPkts > QueueCap
        nextTxq == IF direct THEN txq
                   ELSE IF addPkts > 0 THEN Min(txq + addPkts, QueueCap)
                   ELSE IF canPump THEN txq - 1
                   ELSE txq
        nextQbuf == IF direct THEN Min(qbuf + addPkts, QuicCap)
                    ELSE IF canPump THEN Min(qbuf + 1, QuicCap)
                    ELSE IF op = 5 /\ qbuf > 0 THEN qbuf - 1
                    ELSE qbuf
        nextSettle == IF op = 6 THEN 3
                      ELSE IF op = 3 THEN settle - settleN
                      ELSE settle
    IN /\ txq' = nextTxq
       /\ qbuf' = nextQbuf
       /\ settle' = nextSettle
       /\ evicted' = (evicted \/ directEvict \/ pumpEvict)
       /\ overflow' = (overflow \/ qOverflow)
       /\ oversize' = (oversize \/ settleN > SettleBudget)
       /\ stable' = (stable \/ op = 7)
       /\ path' = 8 * path + op
       /\ IF Mode = "fixed" THEN PrintT(<<path', nextTxq, nextQbuf, nextSettle, addPkts, canPump>>)
          ELSE TRUE

TxPace == txq > 0 /\ qbuf < QuicCap /\ Step(4)
WireDrain == qbuf > 0 /\ Step(5)
SettleTick == settle > 0 /\ txq < Backpressure /\ Step(3)
Heal == ~stable /\ Step(7)

Next == Step(4) \/ Step(5) \/ Step(3) \/ Heal
        \/ (~stable /\ \E op \in {1, 2, 6} :
            /\ (op = 2 => txq = 0 /\ qbuf = 0)
            /\ (op = 6 => settle = 0)
            /\ Step(op))

Spec == Init /\ [][Next]_vars
        /\ WF_vars(Heal)
        /\ WF_vars(TxPace)
        /\ WF_vars(WireDrain)
        /\ WF_vars(SettleTick)

NoSelfEviction == ~evicted
NoQueueOverflow == ~overflow
BoundedSettle == ~oversize
Recovery == <>[](txq = 0 /\ qbuf = 0 /\ settle = 0)
=============================================================================
