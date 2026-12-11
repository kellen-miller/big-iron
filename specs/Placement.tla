----------------------------- MODULE Placement -----------------------------
(***************************************************************************)
(* Placement of app units on machines, restart after a machine fails,     *)
(* moving a unit with its state, and the change of voters that follows   *)
(* a failure.                                                              *)
(*                                                                         *)
(* Every machine is a member of the mainframe from the start.  Some        *)
(* members are voters; the rest receive the state and run units but do    *)
(* not count towards the majority.  The replicated state is one shared     *)
(* record that changes atomically, and it can change only while a          *)
(* majority of the voters is alive (CanCommit).  CanCommit stands for      *)
(* "there is a leader that a majority follows"; the leader's duties are    *)
(* actions that read the record.  A change of voters takes two steps, as  *)
(* in the consensus library: first the old and the new set decide          *)
(* together, then the new set alone.  The record keeps the old set in      *)
(* `replaced` between the two, and every change needs both majorities      *)
(* until the second step.                                                  *)
(*                                                                         *)
(* The part of the record that says what runs where (each app's placement *)
(* and its move in progress) is kept as a log of its successive values.   *)
(* A machine never reads the current value: it acts on its view, an       *)
(* earlier value of the log, and Observe moves the view to any later      *)
(* value, so a machine sees the record late and may skip values.  Values  *)
(* no live machine can still observe are dropped from the log.            *)
(*                                                                         *)
(* A placement carries an incarnation, fresh each time the placement is   *)
(* set, and `carried`: the move that set it, if one did.  A unit keeps    *)
(* state, a small counter that serving increases.  A machine runs at most *)
(* one unit of an app, tagged with an incarnation and possibly frozen for *)
(* a move it is the source of, and holds at most one frozen copy received *)
(* for a move it is the target of.  A move freezes the source's unit,     *)
(* hands a copy of its state to the target, and is then completed (the    *)
(* target adopts the copy under a new incarnation) or aborted (the source *)
(* resumes).  Which machine serves is decided by the local rule alone,    *)
(* from the machine's view and its own units.                              *)
(*                                                                         *)
(* `alive` is the environment's truth.  The leader never reads it: a dead  *)
(* machine stays eligible until it is detected, and a live machine that    *)
(* was silent for too long can be marked down by mistake (Suspect).        *)
(*                                                                         *)
(* Not a safety property: two machines may serve the same app for a       *)
(* while.  When a live machine is wrongly marked down, the app is placed   *)
(* elsewhere under a new incarnation and starts from a fresh state there, *)
(* while the old machine keeps serving its own copy until SelfStop.  The  *)
(* two never share an incarnation or a state (NoFork), and the old        *)
(* machine's state is lost with it: a failure, unlike a move, does not    *)
(* keep state (Continuity says nothing once a machine is marked down).    *)
(*                                                                         *)
(* Left out on purpose: consensus itself, networking and time.  "Silent    *)
(* for longer than the grace period" is a choice the model makes, and so  *)
(* is the leader's time limit on a move (AbortMove may happen at any      *)
(* time).  Copies sent for a move stay in flight for ever, so any of them *)
(* may arrive late or twice.  Machines never come back, so a mainframe    *)
(* that loses CanCommit is stranded for good.  Joining is not modelled:   *)
(* every machine is a member from the start.  The implementation's choice *)
(* of the least loaded machine, its requirement that every voter          *)
(* acknowledged recently before growing, its Prepare call and its routing *)
(* of requests are left out; they only remove behaviours.  The model      *)
(* stops once the bounds are used up and every duty is done; that is      *)
(* correct, so the model configurations turn deadlock checking off.        *)
(***************************************************************************)
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS
    Machines,       \* every machine; all are members from the start
    InitialVoters,  \* the voters the mainframe starts with
    Apps,           \* the apps an operator may deploy
    MaxCrashes,     \* bound on crashes; keeps the model finite
    MaxSuspicions,  \* bound on false alarms; keeps the model finite
    MaxRedeploys,   \* bound on deploying an app again; keeps the model finite
    MaxMoves,       \* bound on moves begun; keeps the model finite
    MaxCount        \* bound on a unit's counter; keeps the model finite

ASSUME MachinesAssumption == IsFiniteSet(Machines) /\ Machines # {}
ASSUME InitialVotersAssumption ==
    /\ InitialVoters \subseteq Machines
    /\ Cardinality(InitialVoters) % 2 = 1
ASSUME AppsAssumption == IsFiniteSet(Apps)
ASSUME MaxCrashesAssumption == MaxCrashes \in Nat
ASSUME MaxSuspicionsAssumption == MaxSuspicions \in Nat
ASSUME MaxRedeploysAssumption == MaxRedeploys \in Nat
ASSUME MaxMovesAssumption == MaxMoves \in Nat
ASSUME MaxCountAssumption == MaxCount \in Nat

VARIABLES
    alive,        \* the machines that are really running; the leader never reads it
    voters,       \* the machines the record lists as voters
    down,         \* the machines the record has marked down
    deployed,     \* the apps that have been deployed
    incarnations, \* incarnations[a]: the last incarnation the record gave a
    moves,        \* the number of moves begun; the last move id
    log,          \* the values of the placements and moves some live machine may still observe
    view,         \* view[m]: the index in log of m's view, or 0 once m is not alive
    unit,         \* unit[m][a]: the unit of a that m is running, or NoUnit
    held,         \* held[m][a]: the frozen copy of a that m holds for a move, or NoHeld
    copies,       \* the copies sent for moves; they stay in flight
    replaced,     \* the voters being replaced by a half-done change, or NoChange
    crashes,      \* number of Crash steps so far
    suspicions,   \* number of Suspect steps so far
    redeploys,    \* number of times an app was deployed again
    answered,     \* answered[a]: history, the highest count answered under a's current incarnation
    floor         \* floor[id]: history, answered[a] when move id was begun

vars == <<alive, voters, down, deployed, incarnations, moves, log, view, unit,
          held, copies, replaced, crashes, suspicions, redeploys, answered, floor>>

\* An app that is not placed, including one that is not deployed yet.
NoMachine == "none"

\* No move: the id of a move that does not exist.  Move ids start at 1.
NoMove == 0

\* Incarnations start at 1; 0 belongs to no placement and no unit.
NoPlacement == [node |-> NoMachine, inc |-> 0, carried |-> NoMove]
NotMoving == [id |-> NoMove, to |-> NoMachine]
NoUnit == [inc |-> 0, frozenFor |-> NoMove, count |-> 0, lineage |-> 0]
NoHeld == [moveId |-> NoMove, count |-> 0, lineage |-> 0]

\* No change of voters is half done.  A voter set is never empty, so the
\* empty set cannot be mistaken for one (State::replaced_voters is None).
NoChange == {}

Counts == 0..MaxCount
MoveIds == 1..MaxMoves

\* A unit's lineage names the fresh start its state descends from: the
\* incarnation it was started fresh under.  A move copies it.
Placements ==
    {NoPlacement} \cup [node : Machines, inc : Nat \ {0}, carried : {NoMove} \cup MoveIds]
Movings == {NotMoving} \cup [id : MoveIds, to : Machines]
Units ==
    {NoUnit} \cup [inc : Nat \ {0}, frozenFor : {NoMove} \cup MoveIds,
                   count : Counts, lineage : Nat \ {0}]
Helds == {NoHeld} \cup [moveId : MoveIds, count : Counts, lineage : Nat \ {0}]
Copies == [app : Apps, id : MoveIds, to : Machines, count : Counts, lineage : Nat \ {0}]

\* A value of the placements and the moves in progress.
AppState == [placement : [Apps -> Placements], moving : [Apps -> Movings]]

\* The current value of the record: what the leader reads.
placement == log[Len(log)].placement
moving == log[Len(log)].moving

\* What machine m believes the record says.
View(m) == log[view[m]]

Min(s) == CHOOSE x \in s : \A y \in s : x <= y
Max(x, y) == IF x >= y THEN x ELSE y

TypeOK ==
    /\ alive \subseteq Machines
    /\ voters \subseteq Machines
    /\ down \subseteq Machines
    /\ deployed \subseteq Apps
    /\ incarnations \in [Apps -> Nat]
    /\ moves \in 0..MaxMoves
    /\ Len(log) >= 1
    /\ \A i \in 1..Len(log) : log[i] \in AppState
    /\ \A a \in Apps \ deployed : placement[a] = NoPlacement
    /\ view \in [Machines -> 0..Len(log)]
    /\ \A m \in alive : view[m] >= 1
    /\ unit \in [Machines -> [Apps -> Units]]
    /\ held \in [Machines -> [Apps -> Helds]]
    /\ copies \subseteq Copies
    /\ replaced \subseteq Machines
    /\ crashes \in 0..MaxCrashes
    /\ suspicions \in 0..MaxSuspicions
    /\ redeploys \in 0..MaxRedeploys
    /\ answered \in [Apps -> Counts]
    /\ floor \in [MoveIds -> Counts]

\* More than half of the machines in s are alive.
MajorityAlive(s) == 2 * Cardinality(s \cap alive) > Cardinality(s)

\* The record can change: a majority of the voters is alive, and a majority
\* of the replaced voters too while a change of voters is half done.
CanCommit ==
    /\ MajorityAlive(voters)
    /\ replaced # NoChange => MajorityAlive(replaced)

\* The record's placements and moves change to p and mv.  Machines see the
\* new value only when they observe it.  A step that leaves them as they
\* were adds nothing a machine could observe.
Commit(p, mv) ==
    LET s == [placement |-> p, moving |-> mv]
    IN log' = IF s = log[Len(log)] THEN log ELSE Append(log, s)

\* Drop the values of the log that no machine in live can still observe,
\* and renumber the views of the live machines.  This keeps equal states
\* equal; it removes no behaviour.
Settle(lg, vw, live) ==
    LET lo == Min({vw[m] : m \in live} \cup {Len(lg)})
    IN [log |-> SubSeq(lg, lo, Len(lg)),
        view |-> [m \in Machines |-> IF m \in live THEN vw[m] - lo + 1 ELSE 0]]

Init ==
    /\ alive = Machines
    /\ voters = InitialVoters
    /\ down = {}
    /\ deployed = {}
    /\ incarnations = [a \in Apps |-> 0]
    /\ moves = 0
    /\ log = <<[placement |-> [a \in Apps |-> NoPlacement],
                moving |-> [a \in Apps |-> NotMoving]]>>
    /\ view = [m \in Machines |-> 1]
    /\ unit = [m \in Machines |-> [a \in Apps |-> NoUnit]]
    /\ held = [m \in Machines |-> [a \in Apps |-> NoHeld]]
    /\ copies = {}
    /\ replaced = NoChange
    /\ crashes = 0
    /\ suspicions = 0
    /\ redeploys = 0
    /\ answered = [a \in Apps |-> 0]
    /\ floor = [i \in MoveIds |-> 0]

-----------------------------------------------------------------------------
(* The record: apps, placements and moves *)

\* An operator deploys an app.  A new app starts with no placement.
\* Deploying a placed app again gives it a new incarnation on the same
\* machine with nothing carried, and ends its move: its units start fresh.
Deploy(a) ==
    /\ CanCommit
    /\ IF a \notin deployed
       THEN /\ deployed' = deployed \cup {a}
            /\ UNCHANGED <<incarnations, log, redeploys, answered>>
       ELSE /\ placement[a] # NoPlacement
            /\ redeploys < MaxRedeploys
            /\ incarnations' = [incarnations EXCEPT ![a] = @ + 1]
            /\ Commit([placement EXCEPT ![a] = [node |-> @.node,
                                                inc |-> incarnations'[a],
                                                carried |-> NoMove]],
                      [moving EXCEPT ![a] = NotMoving])
            /\ redeploys' = redeploys + 1
            /\ answered' = [answered EXCEPT ![a] = 0]
            /\ UNCHANGED deployed
    /\ UNCHANGED <<alive, voters, down, moves, view, unit, held, copies,
                   replaced, crashes, suspicions, floor>>

\* The leader places an app that has no placement on a machine that is not
\* marked down, under a new incarnation.  The machine need not be a voter,
\* and need not be alive: the leader cannot know about a crash it has not
\* detected yet.  Any eligible machine may be chosen, which covers every
\* placement policy.
Place(a, m) ==
    /\ CanCommit
    /\ a \in deployed
    /\ placement[a] = NoPlacement
    /\ m \notin down
    /\ incarnations' = [incarnations EXCEPT ![a] = @ + 1]
    /\ Commit([placement EXCEPT ![a] = [node |-> m, inc |-> incarnations'[a], carried |-> NoMove]],
              moving)
    /\ answered' = [answered EXCEPT ![a] = 0]
    /\ UNCHANGED <<alive, voters, down, deployed, moves, view, unit, held, copies,
                   replaced, crashes, suspicions, redeploys, floor>>

\* An operator moves a placed app to another machine that is not marked
\* down.  One move at a time in the whole mainframe.  floor records the
\* highest count answered so far under the incarnation being moved.
BeginMove(a, m) ==
    /\ CanCommit
    /\ placement[a] # NoPlacement
    /\ placement[a].node # m
    /\ m \notin down
    /\ \A b \in Apps : moving[b] = NotMoving
    /\ moves < MaxMoves
    /\ moves' = moves + 1
    /\ Commit(placement, [moving EXCEPT ![a] = [id |-> moves', to |-> m]])
    /\ floor' = [floor EXCEPT ![moves'] = answered[a]]
    /\ UNCHANGED <<alive, voters, down, deployed, incarnations, view, unit, held,
                   copies, replaced, crashes, suspicions, redeploys, answered>>

\* The source proposes completing the move once the target holds its copy
\* (the target's acknowledgement).  The app is placed on the target under a
\* new incarnation, carrying the move.
CompleteMove(a, id) ==
    /\ CanCommit
    /\ id # NoMove
    /\ moving[a].id = id
    /\ held[moving[a].to][a].moveId = id
    /\ incarnations' = [incarnations EXCEPT ![a] = @ + 1]
    /\ Commit([placement EXCEPT ![a] = [node |-> moving[a].to,
                                        inc |-> incarnations'[a],
                                        carried |-> id]],
              [moving EXCEPT ![a] = NotMoving])
    /\ answered' = [answered EXCEPT ![a] = 0]
    /\ UNCHANGED <<alive, voters, down, deployed, moves, view, unit, held, copies,
                   replaced, crashes, suspicions, redeploys, floor>>

\* A move is given up: a step failed, or the leader's time limit passed.
\* It may happen at any time while the move is in progress.  The placement
\* is left alone.
AbortMove(a, id) ==
    /\ CanCommit
    /\ id # NoMove
    /\ moving[a].id = id
    /\ Commit(placement, [moving EXCEPT ![a] = NotMoving])
    /\ UNCHANGED <<alive, voters, down, deployed, incarnations, moves, view, unit,
                   held, copies, replaced, crashes, suspicions, redeploys,
                   answered, floor>>

-----------------------------------------------------------------------------
(* What a machine runs *)

\* A live machine's view moves to any later value of the record, up to the
\* current one, possibly skipping values in between.
Observe(m) ==
    /\ m \in alive
    /\ \E i \in view[m] + 1 .. Len(log) :
        LET s == Settle(log, [view EXCEPT ![m] = i], alive)
        IN /\ log' = s.log
           /\ view' = s.view
    /\ UNCHANGED <<alive, voters, down, deployed, incarnations, moves, unit, held,
                   copies, replaced, crashes, suspicions, redeploys, answered, floor>>

\* The local rule: the running and held unit of a that m should have, from
\* m's view and m's own units only.
\*
\* - Placed here.  A running unit of the placement's incarnation is kept,
\*   and resumed if it is frozen for a move that is not in progress.  Else
\*   a held copy for the move the placement carries is adopted: it runs
\*   under the placement's incarnation with its state.  Else whatever is
\*   running or held is dropped and the unit starts fresh.
\* - Not placed here.  A running unit is dropped.  A held copy is kept only
\*   while its move is in progress towards this machine.
LocalRule(m, a) ==
    LET v == View(m)
        p == v.placement[a]
        mv == v.moving[a]
        u == unit[m][a]
        h == held[m][a]
    IN IF p.node = m
       THEN IF u # NoUnit /\ u.inc = p.inc
            THEN [unit |-> IF mv.id # u.frozenFor
                           THEN [u EXCEPT !.frozenFor = NoMove]
                           ELSE u,
                  held |-> NoHeld]
            ELSE IF h # NoHeld /\ h.moveId = p.carried
            THEN [unit |-> [inc |-> p.inc, frozenFor |-> NoMove,
                            count |-> h.count, lineage |-> h.lineage],
                  held |-> NoHeld]
            ELSE [unit |-> [inc |-> p.inc, frozenFor |-> NoMove,
                            count |-> 0, lineage |-> p.inc],
                  held |-> NoHeld]
       ELSE [unit |-> NoUnit,
             held |-> IF mv.id = h.moveId /\ mv.to = m THEN h ELSE NoHeld]

\* A live machine brings its units of a in line with the local rule.
Align(m, a) ==
    /\ m \in alive
    /\ LET r == LocalRule(m, a)
       IN /\ r # [unit |-> unit[m][a], held |-> held[m][a]]
          /\ unit' = [unit EXCEPT ![m][a] = r.unit]
          /\ held' = [held EXCEPT ![m][a] = r.held]
    /\ UNCHANGED <<alive, voters, down, deployed, incarnations, moves, log, view,
                   copies, replaced, crashes, suspicions, redeploys, answered, floor>>

\* A running unit that is not frozen answers a request and its count
\* increases.  The history records the count answered when the unit runs
\* the record's current incarnation of a; a machine still serving one the
\* record has replaced is not counted.
Serve(m, a) ==
    /\ m \in alive
    /\ unit[m][a] # NoUnit
    /\ unit[m][a].frozenFor = NoMove
    /\ unit[m][a].count < MaxCount
    /\ unit' = [unit EXCEPT ![m][a].count = @ + 1]
    /\ answered' = IF unit[m][a].inc = placement[a].inc
                   THEN [answered EXCEPT ![a] = Max(@, unit'[m][a].count)]
                   ELSE answered
    /\ UNCHANGED <<alive, voters, down, deployed, incarnations, moves, log, view,
                   held, copies, replaced, crashes, suspicions, redeploys, floor>>

-----------------------------------------------------------------------------
(* Carrying a move out *)

\* The source, seeing a move of a unit it runs under the placement's
\* incarnation, freezes it for that move.
Freeze(m, a) ==
    /\ m \in alive
    /\ LET v == View(m)
           u == unit[m][a]
       IN /\ v.moving[a] # NotMoving
          /\ v.placement[a].node = m
          /\ u # NoUnit
          /\ u.inc = v.placement[a].inc
          /\ u.frozenFor # v.moving[a].id
          /\ unit' = [unit EXCEPT ![m][a].frozenFor = v.moving[a].id]
    /\ UNCHANGED <<alive, voters, down, deployed, incarnations, moves, log, view,
                   held, copies, replaced, crashes, suspicions, redeploys, answered, floor>>

\* The source hands a copy of a unit frozen for a move it still sees in
\* progress to the target.  The copy stays in flight.
Send(m, a) ==
    /\ m \in alive
    /\ LET mv == View(m).moving[a]
           u == unit[m][a]
           c == [app |-> a, id |-> mv.id, to |-> mv.to, count |-> u.count, lineage |-> u.lineage]
       IN /\ mv # NotMoving
          /\ u # NoUnit
          /\ u.frozenFor = mv.id
          /\ c \notin copies
          /\ copies' = copies \cup {c}
    /\ UNCHANGED <<alive, voters, down, deployed, incarnations, moves, log, view,
                   unit, held, replaced, crashes, suspicions, redeploys, answered, floor>>

\* The target holds a copy only if its view shows that move in progress
\* towards it.  A copy for a move it already holds changes nothing.
Accept(m, c) ==
    /\ m \in alive
    /\ c.to = m
    /\ View(m).moving[c.app] = [id |-> c.id, to |-> m]
    /\ held[m][c.app].moveId # c.id
    /\ held' = [held EXCEPT ![m][c.app] = [moveId |-> c.id, count |-> c.count,
                                           lineage |-> c.lineage]]
    /\ UNCHANGED <<alive, voters, down, deployed, incarnations, moves, log, view,
                   unit, copies, replaced, crashes, suspicions, redeploys, answered, floor>>

-----------------------------------------------------------------------------
(* Failure *)

\* A machine stops for good: it loses its units and its view.
Halt(m) ==
    /\ alive' = alive \ {m}
    /\ unit' = [unit EXCEPT ![m] = [a \in Apps |-> NoUnit]]
    /\ held' = [held EXCEPT ![m] = [a \in Apps |-> NoHeld]]
    /\ LET s == Settle(log, view, alive')
       IN /\ log' = s.log
          /\ view' = s.view

\* A live machine stops and loses everything it was running.
Crash(m) ==
    /\ m \in alive
    /\ crashes < MaxCrashes
    /\ Halt(m)
    /\ crashes' = crashes + 1
    /\ UNCHANGED <<voters, down, deployed, incarnations, moves, copies, replaced,
                   suspicions, redeploys, answered, floor>>

\* The shared effect of Detect and Suspect: the record marks m down, clears
\* every placement on it, and ends every move to it or from it.
MarkDown(m) ==
    /\ CanCommit
    /\ m \notin down
    /\ down' = down \cup {m}
    /\ Commit([a \in Apps |-> IF placement[a].node = m THEN NoPlacement ELSE placement[a]],
              [a \in Apps |-> IF placement[a].node = m \/ moving[a].to = m
                              THEN NotMoving
                              ELSE moving[a]])

\* The leader marks a dead machine down.  This is the correct case.
Detect(m) ==
    /\ m \notin alive
    /\ MarkDown(m)
    /\ UNCHANGED <<alive, voters, deployed, incarnations, moves, view, unit, held,
                   copies, replaced, crashes, suspicions, redeploys, answered, floor>>

\* The leader marks a live machine down: it was silent for too long.
Suspect(m) ==
    /\ m \in alive
    /\ suspicions < MaxSuspicions
    /\ MarkDown(m)
    /\ suspicions' = suspicions + 1
    /\ UNCHANGED <<alive, voters, deployed, incarnations, moves, view, unit, held,
                   copies, replaced, crashes, redeploys, answered, floor>>

\* A live machine that is marked down stops, losing what it was running.
\* In the implementation it stops when it sees itself marked down, or when
\* it has not heard from the mainframe for longer than its serving lease,
\* which is shorter than the grace period.  Not counted as a crash.
SelfStop(m) ==
    /\ m \in alive
    /\ m \in down
    /\ Halt(m)
    /\ UNCHANGED <<voters, down, deployed, incarnations, moves, copies, replaced,
                   crashes, suspicions, redeploys, answered, floor>>

-----------------------------------------------------------------------------
(* Who votes *)

\* The leader starts swapping voter d, which is marked down and not alive,
\* for s, which is not a voter and not marked down.  The implementation
\* requires that d has stopped acknowledging the leader, which is what the
\* leader can see of "not alive".  s need not be alive: the leader last
\* heard from it a moment ago and it may have died since.
Replace(d, s) ==
    /\ CanCommit
    /\ replaced = NoChange
    /\ d \in voters
    /\ d \in down
    /\ d \notin alive
    /\ s \notin voters
    /\ s \notin down
    /\ replaced' = voters
    /\ voters' = (voters \ {d}) \cup {s}
    /\ UNCHANGED <<alive, down, deployed, incarnations, moves, log, view, unit, held,
                   copies, crashes, suspicions, redeploys, answered, floor>>

\* The leader starts adding two non-voters at once.  As with Replace, they
\* need not be alive.
Grow(s1, s2) ==
    /\ CanCommit
    /\ replaced = NoChange
    /\ voters \cap down = {}
    /\ s1 # s2
    /\ {s1, s2} \cap (voters \cup down) = {}
    /\ replaced' = voters
    /\ voters' = voters \cup {s1, s2}
    /\ UNCHANGED <<alive, down, deployed, incarnations, moves, log, view, unit, held,
                   copies, crashes, suspicions, redeploys, answered, floor>>

\* The leader completes a change of voters.  CanCommit here means both the
\* old and the new majority.
Finish ==
    /\ CanCommit
    /\ replaced # NoChange
    /\ replaced' = NoChange
    /\ UNCHANGED <<alive, voters, down, deployed, incarnations, moves, log, view,
                   unit, held, copies, crashes, suspicions, redeploys, answered, floor>>

\* Nothing removes a voter without putting another in its place.  A down
\* voter with no replacement stays a voter: with three voters and one dead,
\* dropping it gains nothing, and after a false alarm it would throw away
\* the mainframe's spare.

-----------------------------------------------------------------------------

Next ==
    \/ \E a \in Apps : Deploy(a)
    \/ \E a \in Apps, m \in Machines :
        \/ Place(a, m) \/ BeginMove(a, m)
        \/ Align(m, a) \/ Serve(m, a) \/ Freeze(m, a) \/ Send(m, a)
    \/ \E a \in Apps, id \in MoveIds : CompleteMove(a, id) \/ AbortMove(a, id)
    \/ \E m \in Machines, c \in copies : Accept(m, c)
    \/ \E m \in Machines : Observe(m) \/ Crash(m) \/ Detect(m) \/ Suspect(m) \/ SelfStop(m)
    \/ \E d, s \in Machines : Replace(d, s) \/ Grow(d, s)
    \/ Finish

Spec == Init /\ [][Next]_vars

\* Fairness is on the leader's and the machines' own duties, never on the
\* environment (Crash, Suspect), the operator (Deploy, BeginMove) or the
\* clients (Serve), and not on Grow, which the implementation may decline
\* to do forever.
\*
\* Weak fairness is enough for each of them.  Once CanCommit is false it
\* stays false, because machines never come back, so no duty that needs it
\* can be enabled again and again by CanCommit flickering.  Every other way
\* a duty is disabled is either doing it, or a step that can happen only
\* finitely often (Crash, Suspect, Deploy and BeginMove are bounded, down
\* and the voters only grow, and a view only moves forward).
\*
\* - Place is fair per app, over any machine: the property is that the app
\*   gets some placement, not a particular one.
\* - Observe is each machine's stream of the record, and Align its
\*   reconciliation loop.
\* - AbortMove is the leader's time limit on a move.  The steps that
\*   complete a move are not fair: a move may always end by its time limit.
\* - Detect is the leader's failure detection.
\* - SelfStop is the machine's reaction to being marked down, backed by its
\*   serving lease.
\* - Replace is fair over any pair: a dead voter is eventually swapped for
\*   some non-voter.
\* - Finish is the first rule of membership::next_change.  Without it a
\*   change of voters can stay half done forever.
Fairness ==
    /\ \A a \in Apps :
        /\ WF_vars(\E m \in Machines : Place(a, m))
        /\ WF_vars(\E id \in MoveIds : AbortMove(a, id))
    /\ \A m \in Machines :
        /\ WF_vars(Observe(m))
        /\ \A a \in Apps : WF_vars(Align(m, a))
        /\ WF_vars(Detect(m))
        /\ WF_vars(SelfStop(m))
    /\ WF_vars(\E d, s \in Machines : Replace(d, s))
    /\ WF_vars(Finish)

FairSpec == Spec /\ Fairness

-----------------------------------------------------------------------------
(* Safety *)

\* Every placed app's machine is not marked down.
PlacedOnEligible ==
    \A a \in Apps : placement[a] # NoPlacement => placement[a].node \notin down

\* At most one move is in progress, of a placed app, to another machine
\* that is not marked down.
OneMoveAtATime ==
    \A a \in Apps : moving[a] # NotMoving =>
        /\ placement[a] # NoPlacement
        /\ placement[a].node # moving[a].to
        /\ moving[a].to \notin down
        /\ \A b \in Apps \ {a} : moving[b] = NotMoving

\* A machine that is not alive runs and holds nothing.
RunningOnlyOnLive ==
    \A m \in Machines \ alive, a \in Apps : unit[m][a] = NoUnit /\ held[m][a] = NoHeld

\* The record never forgets that a machine was marked down.
DownIsForever == [][down \subseteq down']_vars

\* The voters are odd in number, before, during and after a change.
VotersOdd ==
    /\ Cardinality(voters) % 2 = 1
    /\ replaced # NoChange => Cardinality(replaced) % 2 = 1

\* Swapping out a dead voter never makes the mainframe depend on more than
\* it did before, at any moment of the change.
ReplaceNeverStrands ==
    (replaced # NoChange /\ Cardinality(replaced) = Cardinality(voters) /\ MajorityAlive(replaced))
        => CanCommit

\* Growing can strand the mainframe only if both new voters die before the
\* change is finished.
GrowStrandsOnlyIfBothDie ==
    (/\ replaced # NoChange
     /\ Cardinality(voters) > Cardinality(replaced)
     /\ MajorityAlive(replaced)
     /\ (voters \ replaced) \cap alive # {})
        => CanCommit

\* m runs a unit of a that is not frozen: one that can answer.
Unfrozen(m, a) == unit[m][a] # NoUnit /\ unit[m][a].frozenFor = NoMove

\* No two machines can both answer for a under the same incarnation, or
\* from states that descend from the same fresh start.  The second part is
\* what a move must not break: the source and the target must never both
\* be unfrozen.
NoFork ==
    \A a \in Apps, m1, m2 \in Machines :
        (m1 # m2 /\ Unfrozen(m1, a) /\ Unfrozen(m2, a)) =>
            /\ unit[m1][a].inc # unit[m2][a].inc
            /\ unit[m1][a].lineage # unit[m2][a].lineage

\* A unit that can answer under a placement set by a completed move has a
\* count at least the highest answered under the moved incarnation before
\* the move was begun.  The placement changes, and the property no longer
\* applies, when the app is deployed again or its machine is marked down.
\* A fresh start after a completed move breaks it.
Continuity ==
    \A a \in Apps, m \in Machines :
        (/\ placement[a].carried # NoMove
         /\ Unfrozen(m, a)
         /\ unit[m][a].inc = placement[a].inc)
            => unit[m][a].count >= floor[placement[a].carried]

-----------------------------------------------------------------------------
(* Liveness *)

\* The record can change and some machine can still take a unit.
Healthy == CanCommit /\ (alive \ down) # {}

\* Some live machine runs a unit of a's current incarnation that is not
\* frozen.
Serving(a) ==
    /\ placement[a] # NoPlacement
    /\ \E m \in alive : Unfrozen(m, a) /\ unit[m][a].inc = placement[a].inc

\* If the mainframe stays healthy, every deployed app is served again.
AppsServed == (<>[]Healthy) => \A a \in Apps : [](a \in deployed => <>Serving(a))

\* If the mainframe stays healthy, a change of voters does not stay half
\* done.
ChangesFinish == (<>[]Healthy) => []<>(replaced = NoChange)

\* If the mainframe stays healthy, a move in progress is eventually
\* completed or aborted.
MovesFinish ==
    (<>[]Healthy) => \A a \in Apps : [](moving[a] # NotMoving => <>(moving[a] = NotMoving))

=============================================================================
