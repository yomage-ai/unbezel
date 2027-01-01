---------------------------- MODULE MobileLifecycle ----------------------------
EXTENDS Naturals, TLC
CONSTANT Mode
\* Mobile remote desktop lifecycle:
\* - App foreground/resigning/background transitions (0=Foreground, 1=Resigning, 2=Background)
\* - Zero-copy GPU surface attach/drain/detach (0=Detached, 1=Attached, 2=Draining)
\* - Network roaming (Wi-Fi <-> 5G), 1-RTT UBRC source rebind, and Relay -> DirectWan upgrade
\* - FirstFrameGate blocking blind control input before a session's first rendered frame
\* - Stale StreamStop / disconnect callbacks from superseded sessions or network epochs
\* Transport path: 0=Lan, 1=Relay, 2=DirectWan. Session: 0=None, 1..2=monotonic ids.
VARIABLES app, surface, in_flight, transport, ubrc_bound,
          session, first_frame, stale_stop,
          disp, adaptive, ctrl,
          exp_disp, exp_adaptive, exp_ctrl,
          gpu_ok, input_ok, session_ok, params_ok

vars == <<app, surface, in_flight, transport, ubrc_bound,
          session, first_frame, stale_stop,
          disp, adaptive, ctrl,
          exp_disp, exp_adaptive, exp_ctrl,
          gpu_ok, input_ok, session_ok, params_ok>>

Init == /\ app = 0 /\ surface = 0 /\ in_flight = FALSE
        /\ transport = 1 /\ ubrc_bound = TRUE
        /\ session = 0 /\ first_frame = FALSE /\ stale_stop = FALSE
        /\ disp = 0 /\ adaptive = FALSE /\ ctrl = FALSE
        /\ exp_disp = 0 /\ exp_adaptive = FALSE /\ exp_ctrl = FALSE
        /\ gpu_ok = TRUE /\ input_ok = TRUE /\ session_ok = TRUE /\ params_ok = TRUE

\* Ops:
\*  1 AttachSurface           2 BeginResign             3 CompleteDrain
\*  4 EnterBackground         5 ReturnForeground        6 StartStream
\*  7 SubmitGpuFrame          8 GpuFrameComplete        9 SendControlInput
\* 10 SwitchTarget           11 NetworkChanged         12 UbrcRebind
\* 13 UpgradeToDirectWan     14 DeliverStaleStop       15 ExplicitStop
\* 16 ToggleViewOnly
Step(op) ==
    LET nextApp == CASE op = 2 -> 1
                     [] op = 4 -> 2
                     [] op = 5 -> 0
                     [] OTHER -> app
        nextSurface == CASE op = 1 -> 1
                         [] op = 2 /\ surface = 1 -> 2
                         [] op = 3 -> 0
                         [] OTHER -> surface
        nextInFlight == CASE op = 3 -> FALSE
                          [] op = 7 -> TRUE
                          [] op = 8 -> FALSE
                          [] OTHER -> in_flight
        nextTransport == CASE op = 6 -> 1
                           [] op = 13 -> 2
                           [] OTHER -> transport
        nextUbrc == CASE op = 6 -> TRUE
                      [] op = 11 -> FALSE
                      [] op = 12 -> TRUE
                      [] op = 13 -> TRUE
                      [] OTHER -> ubrc_bound
        staleKills == op = 14 /\ Mode = "stale_stop" /\ session > 0
        nextSession == CASE op = 6 -> 1
                         [] op \in {10, 13} -> 2
                         [] op = 15 \/ staleKills -> 0
                         [] OTHER -> session
        nextFirst == CASE op \in {6, 10, 13, 15} \/ staleKills -> FALSE
                       [] op = 7 -> TRUE
                       [] OTHER -> first_frame
        nextStale == CASE op \in {10, 11, 13} -> TRUE
                       [] op \in {14, 15} -> FALSE
                       [] OTHER -> stale_stop
        resetBug == op \in {12, 13} /\ Mode = "reset_params"
        nextDisp == CASE op = 6 -> 1
                      [] op = 15 \/ staleKills -> 0
                      [] resetBug -> 0
                      [] OTHER -> disp
        nextAdaptive == CASE op = 6 -> TRUE
                          [] op = 15 \/ staleKills -> FALSE
                          [] resetBug -> FALSE
                          [] OTHER -> adaptive
        nextCtrl == CASE op = 6 -> TRUE
                      [] op = 15 \/ staleKills -> FALSE
                      [] op = 16 -> ~ctrl
                      [] resetBug -> FALSE
                      [] OTHER -> ctrl
        nextExpDisp == CASE op = 6 -> 1
                         [] op = 15 \/ staleKills -> 0
                         [] OTHER -> exp_disp
        nextExpAdaptive == CASE op = 6 -> TRUE
                             [] op = 15 \/ staleKills -> FALSE
                             [] OTHER -> exp_adaptive
        nextExpCtrl == CASE op = 6 -> TRUE
                         [] op = 15 \/ staleKills -> FALSE
                         [] op = 16 -> ~ctrl
                         [] OTHER -> exp_ctrl
    IN /\ app' = nextApp
       /\ surface' = nextSurface
       /\ in_flight' = nextInFlight
       /\ transport' = nextTransport
       /\ ubrc_bound' = nextUbrc
       /\ session' = nextSession
       /\ first_frame' = nextFirst
       /\ stale_stop' = nextStale
       /\ disp' = nextDisp
       /\ adaptive' = nextAdaptive
       /\ ctrl' = nextCtrl
       /\ exp_disp' = nextExpDisp
       /\ exp_adaptive' = nextExpAdaptive
       /\ exp_ctrl' = nextExpCtrl
       /\ gpu_ok' = (gpu_ok /\ (op # 7 \/ (app = 0 /\ surface = 1)))
       /\ input_ok' = (input_ok /\ (op # 9 \/ (session > 0 /\ app = 0 /\ ctrl /\ first_frame)))
       /\ session_ok' = (session_ok /\ ~staleKills)
       /\ params_ok' = (params_ok /\ (nextSession = 0 \/ (nextDisp = nextExpDisp
                                                          /\ nextAdaptive = nextExpAdaptive
                                                          /\ nextCtrl = nextExpCtrl)))
       /\ IF Mode = "fixed"
          THEN PrintT(<<app, surface, in_flight, transport, ubrc_bound,
                        session, first_frame, stale_stop, disp, adaptive, ctrl, op,
                        nextApp, nextSurface, nextInFlight, nextTransport, nextUbrc,
                        nextSession, nextFirst, nextStale, nextDisp, nextAdaptive, nextCtrl>>)
          ELSE TRUE

Next == (app = 0 /\ surface = 0 /\ Step(1))
     \/ (app = 0 /\ Step(2))
     \/ (surface = 2 /\ Step(3))
     \/ (app = 1 /\ (surface = 0 \/ Mode = "async_detach") /\ Step(4))
     \/ (app = 2 /\ Step(5))
     \/ (app = 0 /\ session = 0 /\ Step(6))
     \/ (session > 0 /\ ((app = 0 /\ surface = 1) \/ (Mode = "async_detach" /\ app \in {1, 2})) /\ Step(7))
     \/ (in_flight /\ Step(8))
     \/ (session > 0 /\ app = 0 /\ ctrl /\ (first_frame \/ Mode = "blind_input") /\ Step(9))
     \/ (session = 1 /\ app = 0 /\ Step(10))
     \/ (session > 0 /\ transport = 1 /\ ubrc_bound /\ Step(11))
     \/ (session > 0 /\ transport = 1 /\ ~ubrc_bound /\ Step(12))
     \/ (session = 1 /\ transport = 1 /\ ubrc_bound /\ app = 0 /\ Step(13))
     \/ (stale_stop /\ Step(14))
     \/ (session > 0 /\ Step(15))
     \/ (session > 0 /\ app = 0 /\ Step(16))

Spec == Init /\ [][Next]_vars

NoGpuSubmitAfterDetach ==
    /\ gpu_ok
    /\ (surface = 0 => ~in_flight)
    /\ (app = 2 => ~in_flight /\ surface = 0)

NoBlindInputBeforeFirstFrame == input_ok

NewSessionNeverStoppedByStaleEvent == session_ok

UpgradePreservesParams ==
    /\ params_ok
    /\ (session > 0 => disp = exp_disp /\ adaptive = exp_adaptive /\ ctrl = exp_ctrl)
================================================================================
