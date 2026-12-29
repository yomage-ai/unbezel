----------------------------- MODULE DecodeEpoch -----------------------------
EXTENDS Naturals, TLC
CONSTANT Mode
\* Submit the same wire frame ID and capture timestamp in two lifetimes.
\* Callbacks may be delayed, duplicated, or delivered out of order.
VARIABLES epoch, reset, submitted, pending, visible, width, watermark, ltr, path
View == <<epoch,reset,submitted,pending,visible,width,watermark,ltr>>
vars == <<View,path>>
Init == /\ epoch=1 /\ reset=0 /\ submitted={} /\ pending=0 /\ visible=0
        /\ width=64 /\ watermark=0 /\ ltr=0 /\ path=0
\* 1 submit, 2 resize, 3 decoder error, 4 warm reuse, 5/6 output 1/2,
\* 7 a delta decodes at a conflicting size after the keyframe.
Step(op) ==
    LET flush == op \in 2..4
        aliases == (Mode="resize" /\ reset=2) \/ (Mode="error" /\ reset=3)
                   \/ (Mode="warm" /\ reset=4)
        callback == IF op \in {5,6} THEN op-4 ELSE 0
        publish == callback#0 /\ pending#0 /\ (aliases \/ pending=callback)
        infer == op=7 /\ Mode="delta"
    IN /\ epoch'=IF flush THEN 2 ELSE epoch
       /\ reset'=IF flush THEN op ELSE reset
       /\ submitted'=IF op=1 THEN submitted \cup {epoch} ELSE submitted
       /\ pending'=IF op=1 THEN epoch ELSE IF publish \/ flush THEN 0 ELSE pending
       /\ visible'=IF publish THEN callback ELSE visible
       /\ width'=IF op=2 THEN 128 ELSE IF infer THEN 192 ELSE width
       /\ watermark'=IF publish THEN 8 ELSE IF infer THEN 9 ELSE watermark
       /\ ltr'=IF publish THEN 7 ELSE IF infer THEN 8 ELSE IF op=7 THEN 0 ELSE ltr
       /\ path'=8*path+op
       /\ IF Mode="fixed" THEN PrintT(<<path',pending',visible',width',watermark',ltr'>>) ELSE TRUE
Next == (epoch \notin submitted /\ Step(1))
     \/ (epoch=1 /\ visible=0 /\ \E op \in 2..4 : Step(op))
     \/ (\E id \in submitted : Step(id+4))
     \/ (visible#0 /\ Step(7))
Spec == Init /\ [][Next]_vars
Geometry == /\ width=(IF reset=2 THEN 128 ELSE 64)
            /\ watermark=(IF visible=0 THEN 0 ELSE 8)
            /\ ltr=0 \/ ltr<watermark
Current == visible=0 \/ visible=epoch
Pending == pending=0 \/ (pending=epoch /\ visible=0)
==============================================================================
