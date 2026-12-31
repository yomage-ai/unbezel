----------------------------- MODULE Presentation -----------------------------
EXTENDS Integers, TLC
CONSTANT Mode
\* 1/2 publish a desktop/video surface. 3 CPU fallback, 4 failed readback,
\* 5 redraw, 6 resize the CPU desktop. Slots hold a pixel generation or Empty.
Empty == 2
VARIABLES surface, rgba, desktop, size, epoch, switched, path
View == <<surface,rgba,desktop,size,epoch,switched>>
vars == <<View,path>>
Gpu == surface # Empty
Front == IF Gpu THEN surface ELSE rgba
Init == /\ surface=0 /\ rgba=Empty /\ desktop=TRUE /\ size=0 /\ epoch=0
        /\ switched=FALSE /\ path=0
Step(op) ==
    LET fresh == op \in {1,2}
        n == IF fresh THEN 1-epoch ELSE epoch
        toggle == Mode="toggle" /\ op=1
        release == op \in {3,6} \/ toggle \/ (Mode="blank" /\ op=4)
        native == IF release THEN Empty ELSE IF fresh THEN n ELSE surface
        cpu == CASE toggle -> n
                 [] fresh -> Empty
                 [] Mode="stale" /\ op=3 -> 1-Front
                 [] op \in {3,6} -> Front
                 [] OTHER -> rgba
        s == CASE native#Empty -> 0 [] op=6 -> 2 [] op=3 \/ toggle -> 1 [] OTHER -> size
    IN /\ surface'=native /\ rgba'=cpu /\ size'=s /\ epoch'=n
       /\ desktop'=IF fresh THEN op=1 ELSE desktop
       /\ switched'=(Gpu /\ fresh /\ native=Empty)
       /\ path'=10*path+op
       /\ IF Mode="fixed" THEN PrintT(<<path',native#Empty,desktop',s,n>>) ELSE TRUE
Next == \E op \in 1..6 : (op=4 => Gpu) /\ (op=6 => ~Gpu /\ desktop) /\ Step(op)
Spec == Init /\ [][Next]_vars
Visible == (Gpu /\ rgba=Empty /\ size=0) \/ (~Gpu /\ rgba#Empty /\ size \in {1,2})
Current == Front=Empty \/ Front=epoch
Stable == ~switched
=============================================================================
