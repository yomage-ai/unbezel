----------------------------- MODULE MobileGesture -----------------------------
EXTENDS Naturals, FiniteSets, TLC
CONSTANT Mode
\* UU-style full-screen mobile mouse emulation & direct-touch gesture state machine:
\* - mode: 0 = PointerMode (default full-screen cursor emulation), 1 = DirectTouchMode
\* - Active gesture set (subset of 1..8, empty = Idle):
\*   1 PendingDisambig80ms, 2 PointerMove, 3 LeftDrag, 4 DragLocked,
\*   5 TwoFingerScroll, 6 PinchZoom, 7 RightClick, 8 ThreeFingerSwitch
\* - Sticky modifier keys (`sticky_mods`) & remote held mouse buttons (`left_down`, `right_down`)
\* - External interrupts: SwitchMode, AppBackground, ControlEvicted, TargetSwitch, KeyboardToggle
VARIABLES mode, view_only, gestures, left_down, right_down, sticky_mods,
          drag_open, zoomed, mutated_view_only, unpaired_drag, interrupt_dirty

vars == <<mode, view_only, gestures, left_down, right_down, sticky_mods,
          drag_open, zoomed, mutated_view_only, unpaired_drag, interrupt_dirty>>

Init == /\ mode = 0 /\ view_only = FALSE /\ gestures = {}
        /\ left_down = FALSE /\ right_down = FALSE /\ sticky_mods = FALSE
        /\ drag_open = FALSE /\ zoomed = FALSE
        /\ mutated_view_only = FALSE /\ unpaired_drag = FALSE /\ interrupt_dirty = FALSE

GCode(S) == IF S = {} THEN 0 ELSE CHOOSE x \in S : TRUE

\* Ops:
\*  1 StartPointerMove       2 StartTwoFingerDisambig  3 ResolveTwoFingerScroll
\*  4 ResolvePinchZoom       5 ResolveRightClick       6 StartLeftDrag
\*  7 LockDrag               8 EndDrag                 9 StartThreeFingerSwitch
\* 10 GestureLift           11 ToggleStickyMod        12 ToggleViewOnly
\* 13 SwitchMode            14 AppBackground          15 ControlEvicted
\* 16 TargetSwitch          17 KeyboardToggle
Step(op) ==
    LET isInterrupt == op \in 13..17
        nextMode == IF op = 13 THEN 1 - mode ELSE mode
        nextViewOnly == IF op = 12 THEN ~view_only ELSE view_only
        enteringViewOnly == op = 12 /\ ~view_only
        nextGestures ==
            CASE op = 1 -> {2}
              [] op = 2 -> {1}
              [] op = 3 -> {5}
              [] op = 4 -> IF Mode = "dual_gesture" /\ gestures = {5} THEN gestures \cup {6} ELSE {6}
              [] op = 5 -> {7}
              [] op = 6 -> {3}
              [] op = 7 -> {4}
              [] op = 8 -> {}
              [] op = 9 -> {8}
              [] op = 10 -> {}
              [] enteringViewOnly -> IF gestures = {6} THEN {6} ELSE {}
              [] isInterrupt -> {}
              [] OTHER -> gestures
        orphanDragBug == Mode = "orphan_drag" /\ drag_open /\ op = 8
        stickyLeakBug == Mode = "sticky_leak" /\ sticky_mods /\ op \in {13, 14}
        nextLeft ==
            CASE op = 6 -> TRUE
              [] op = 7 -> left_down
              [] op = 8 \/ isInterrupt \/ enteringViewOnly ->
                   IF orphanDragBug THEN left_down ELSE FALSE
              [] OTHER -> left_down
        nextRight ==
            CASE op = 5 -> TRUE
              [] op = 10 \/ isInterrupt \/ enteringViewOnly -> FALSE
              [] OTHER -> right_down
        nextDragOpen ==
            CASE op = 6 -> TRUE
              [] op = 7 -> drag_open
              [] op = 8 \/ isInterrupt \/ enteringViewOnly ->
                   IF orphanDragBug THEN drag_open ELSE FALSE
              [] OTHER -> drag_open
        nextSticky ==
            CASE op = 11 -> ~sticky_mods
              [] enteringViewOnly -> FALSE
              [] isInterrupt -> IF stickyLeakBug THEN sticky_mods ELSE FALSE
              [] OTHER -> sticky_mods
        nextZoomed == IF op = 4 THEN ~zoomed ELSE zoomed
        mutatesRemote == op \in {3, 5, 6, 11}
    IN /\ mode' = nextMode
       /\ view_only' = nextViewOnly
       /\ gestures' = nextGestures
       /\ left_down' = nextLeft
       /\ right_down' = nextRight
       /\ sticky_mods' = nextSticky
       /\ drag_open' = nextDragOpen
       /\ zoomed' = nextZoomed
       /\ mutated_view_only' = (mutated_view_only \/ (view_only /\ mutatesRemote))
       /\ unpaired_drag' = (unpaired_drag \/ orphanDragBug)
       /\ interrupt_dirty' = (interrupt_dirty \/ (isInterrupt /\ (nextLeft \/ nextRight \/ nextSticky \/ nextDragOpen)))
       /\ IF Mode = "fixed"
          THEN PrintT(<<mode, view_only, GCode(gestures), left_down, right_down, sticky_mods, drag_open, zoomed, op,
                        nextMode, nextViewOnly, GCode(nextGestures), nextLeft, nextRight, nextSticky, nextDragOpen, nextZoomed>>)
          ELSE TRUE

Next == (gestures \in {{}, {2}} /\ Step(1))
     \/ (gestures \in {{}, {2}} /\ Step(2))
     \/ (gestures = {1} /\ (~view_only \/ Mode = "view_only_click") /\ Step(3))
     \/ ((gestures = {1} \/ (Mode = "dual_gesture" /\ gestures = {5})) /\ Step(4))
     \/ (gestures = {1} /\ (~view_only \/ Mode = "view_only_click") /\ Step(5))
     \/ (gestures \in {{}, {2}} /\ (~view_only \/ Mode = "view_only_click") /\ Step(6))
     \/ (gestures = {3} /\ Step(7))
     \/ (gestures \in {{3}, {4}} /\ Step(8))
     \/ (gestures \in {{}, {1}, {2}} /\ Step(9))
     \/ (gestures \in {{1}, {2}, {5}, {6}, {7}, {8}} /\ Step(10))
     \/ ((~view_only \/ Mode = "view_only_click") /\ Step(11))
     \/ Step(12)
     \/ (\E op \in 13..17 : Step(op))

Spec == Init /\ [][Next]_vars

SingleActiveGesture == Cardinality(gestures) <= 1

ZeroStuckButtonsOnInterrupt == ~interrupt_dirty

DragAlwaysPaired ==
    /\ ~unpaired_drag
    /\ (drag_open <=> gestures \in {{3}, {4}})
    /\ (drag_open => left_down)
    /\ (gestures = {} => ~left_down /\ ~right_down /\ ~drag_open)

ViewOnlyBlocksMutation ==
    /\ ~mutated_view_only
    /\ (view_only => ~left_down /\ ~right_down /\ ~sticky_mods /\ ~drag_open /\ (gestures \subseteq {1, 2, 6, 8}))
================================================================================
