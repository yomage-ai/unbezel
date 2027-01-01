---------------------------- MODULE PrivacyCurtain ----------------------------
EXTENDS Naturals, TLC
CONSTANT Mode
Peers == 1..2
\* Controlled-side privacy curtain, same-Personal-Space handoff, physical Escx3
\* emergency escape, and lock_on_disconnect RAII cleanup on disconnect/crash.
\* holder: 0 = none/local, 1 = Desktop A, 2 = Phone C (same Personal Space).
\* curtain: 0 = dismissed, 1..2 = peer owning the active privacy curtain.
VARIABLES holder, curtain, lock_policy, screen_locked,
          escape_ok, handoff_ok, disconnect_ok

vars == <<holder, curtain, lock_policy, screen_locked,
          escape_ok, handoff_ok, disconnect_ok>>

Init == /\ holder = 0 /\ curtain = 0 /\ lock_policy = FALSE /\ screen_locked = FALSE
        /\ escape_ok = TRUE /\ handoff_ok = TRUE /\ disconnect_ok = TRUE

\* Ops:
\*  1 Acquire(p)                 2 EnableCurtain(p, lock=FALSE)
\*  3 EnableCurtain(p, lock=TRUE) 4 DisableCurtain(p)
\*  5 SameSpaceHandoff(q)        6 LocalEscape (Escx3)
\*  7 DisconnectAll              8 AbnormalCrash (RAII guard drop)
\*  9 LocalUnlock
Step(op, p) ==
    LET hadCurtainLock == curtain # 0 /\ lock_policy
        nextHolder ==
            CASE op = 1 -> p
              [] op = 5 -> p
              [] op \in {6, 7, 8} -> 0
              [] OTHER -> holder
        staleOwnerBug == op = 5 /\ curtain # 0 /\ Mode = "stale_owner"
        orphanBug == op \in {7, 8} /\ curtain # 0 /\ Mode = "orphan_curtain"
        nextCurtain ==
            CASE op \in {2, 3} -> p
              [] op = 4 -> 0
              [] op = 5 -> IF staleOwnerBug THEN curtain ELSE 0
              [] op = 6 -> 0
              [] op \in {7, 8} -> IF orphanBug THEN curtain ELSE 0
              [] OTHER -> curtain
        nextPolicy ==
            CASE op = 2 -> FALSE
              [] op = 3 -> TRUE
              [] op \in {4, 5, 6, 7, 8} -> IF staleOwnerBug \/ orphanBug THEN lock_policy ELSE FALSE
              [] OTHER -> lock_policy
        escapeLockBug == op = 6 /\ hadCurtainLock /\ Mode = "escape_locks"
        handoffLockBug == op = 5 /\ hadCurtainLock /\ Mode = "handoff_locks"
        skipLockBug == op \in {7, 8} /\ hadCurtainLock /\ Mode = "skip_lock"
        nextLocked ==
            CASE op = 1 -> FALSE
              [] op = 5 -> IF handoffLockBug THEN TRUE ELSE screen_locked
              [] op = 6 -> IF escapeLockBug THEN TRUE ELSE FALSE
              [] op \in {7, 8} -> IF hadCurtainLock /\ ~skipLockBug THEN TRUE ELSE screen_locked
              [] op = 9 -> FALSE
              [] OTHER -> screen_locked
    IN /\ holder' = nextHolder
       /\ curtain' = nextCurtain
       /\ lock_policy' = nextPolicy
       /\ screen_locked' = nextLocked
       /\ escape_ok' = (escape_ok /\ (op # 6 \/ (nextCurtain = 0 /\ nextHolder = 0 /\ ~nextLocked)))
       /\ handoff_ok' = (handoff_ok /\ (op # 5 \/ ~nextLocked))
       /\ disconnect_ok' = (disconnect_ok /\ (op \notin {7, 8} \/ (nextCurtain = 0 /\ (~hadCurtainLock \/ nextLocked))))
       /\ IF Mode = "fixed"
          THEN PrintT(<<holder, curtain, lock_policy, screen_locked, op, p,
                        nextHolder, nextCurtain, nextPolicy, nextLocked>>)
          ELSE TRUE

Next == (\E p \in Peers : holder = 0 /\ Step(1, p))
     \/ (holder # 0 /\ curtain = 0 /\ Step(2, holder))
     \/ (holder # 0 /\ curtain = 0 /\ Step(3, holder))
     \/ (curtain # 0 /\ Step(4, curtain))
     \/ (\E q \in Peers : holder \in Peers /\ q # holder /\ Step(5, q))
     \/ (holder + curtain > 0 /\ Step(6, 0))
     \/ (holder # 0 /\ Step(7, 0))
     \/ (holder + curtain > 0 /\ Step(8, 0))
     \/ (holder = 0 /\ screen_locked /\ Step(9, 0))

Spec == Init /\ [][Next]_vars

ExclusiveCurtainHolder == (holder # 0 /\ curtain # 0) => curtain = holder

LocalEscapeAlwaysWins == escape_ok

SameSpaceHandoffNeverLocks == handoff_ok

NoOrphanCurtainOnDisconnect ==
    /\ disconnect_ok
    /\ (holder = 0 => curtain = 0)
================================================================================
