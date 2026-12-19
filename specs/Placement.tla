----------------------------- MODULE Placement -----------------------------
(***************************************************************************)
(* Placement of app units on machines, restart after a machine fails,     *)
(* moving a unit with its state, draining a machine before it goes down,  *)
(* and the change of voters that follows a failure.                        *)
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
(* A unit's state descends from a fresh start, its lineage.  A move       *)
(* carries the lineage on; a fresh load or a restart begins a new one.    *)
(* The history keeps, per app, the lineage the record's placement         *)
(* continues and the highest count a client was answered from it, across *)
(* any number of moves.  A unit that dies on its machine (a trap, a       *)
(* request stuck past its deadline, memory exhausted) is started again    *)
(* from nothing under the same incarnation by Restart, which begins a new *)
(* lineage: the one accepted way to lose the state of a placement that    *)
(* continues.                                                              *)
(*                                                                         *)
(* Serve lets any unit that is not frozen answer, whatever its machine's  *)
(* view says; NoFork must hold even then.  With ServeByView it answers    *)
(* only as the code admits a request: when the machine's view places the *)
(* app here under the incarnation of the unit that runs it.               *)
(*                                                                         *)
(* A machine is drained before it is retired: Drain marks it draining and *)
(* ends any move towards it.  A draining machine keeps running and        *)
(* serving its units, still votes and can still fail, but nothing is      *)
(* placed on it or moved to it; moves away from it go on.  FinishDrain    *)
(* marks it down once the record shows nothing placed on it and no move   *)
(* to or from it, checked when it applies, not on any machine's view.     *)
(* Both keep the voters a majority (CanStopVoting): Drain counts the other *)
(* voters neither down nor draining, FinishDrain those not down, in every *)
(* voter set in force that holds the machine.  A machine that is draining *)
(* or down is never made a voter.  Which unit moves off a draining        *)
(* machine, and when, is left to the operator's BeginMove, so no drain is *)
(* bound to finish.  A Drain of a machine already draining or down        *)
(* changes nothing, so it is left out.                                    *)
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
(* keep state (the placement after it starts a new lineage, and           *)
(* Continuity follows that one).                                          *)
(*                                                                         *)
(* Left out on purpose: consensus itself, networking and time.  "Silent    *)
(* for longer than the grace period" is a choice the model makes, and so  *)
(* is the leader's time limit on a move (AbortMove may happen at any      *)
(* time).  Copies sent for a move stay in flight for ever, so any of them *)
(* may arrive late or twice.  Machines never come back, so a mainframe    *)
(* that loses CanCommit is stranded for good.  Joining is not modelled:   *)
(* every machine is a member from the start, so a Drain of a joining      *)
(* machine, which marks it down, is not modelled either.  The             *)
(* implementation's choice of the least loaded machine, its requirement   *)
(* that every voter acknowledged recently before growing, its Prepare     *)
(* call, its routing of requests between machines and its serving lease   *)
(* (beyond SelfStop) are left out; they only remove behaviours.  A        *)
(* drain's record of what became of each app is left out too: only the    *)
(* leader's choice of what to move next reads it, and the model leaves    *)
(* that choice to BeginMove.  A leader that marks a draining machine down *)
(* at its time limit does what Suspect does.  The model stops once the    *)
(* bounds are used up and every duty is done; that is correct, so the     *)
(* model configurations turn deadlock checking off.                       *)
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
    MaxCount,       \* bound on a unit's counter; keeps the model finite
    MaxRestarts,    \* bound on units restarted on their machine; keeps the model finite
    MaxDrains,      \* bound on machines drained; keeps the model finite
    ServeByView     \* TRUE: a unit answers only as the code admits a request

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
ASSUME MaxRestartsAssumption == MaxRestarts \in Nat
ASSUME MaxDrainsAssumption == MaxDrains \in Nat
ASSUME ServeByViewAssumption == ServeByView \in BOOLEAN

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
    restarts,     \* number of Restart steps so far; also the last restart's number
    continued,    \* continued[a]: history, the lineage a's current placement continues
    answered,     \* answered[a]: history, the highest count answered from continued[a]
    draining,     \* the machines the record shows draining, or down after draining
    finished      \* history: the machines that went down by FinishDrain

vars == <<alive, voters, down, deployed, incarnations, moves, log, view, unit,
          held, copies, replaced, crashes, suspicions, redeploys, restarts,
          continued, answered, draining, finished>>

\* What only Drain and FinishDrain change.
drainVars == <<draining, finished>>

\* An app that is not placed, including one that is not deployed yet.
NoMachine == "none"

\* No move: the id of a move that does not exist.  Move ids start at 1.
NoMove == 0

\* A unit's lineage names the start its state descends from: <<i, 0>> for
\* a fresh load under incarnation i, <<i, r>> for restart number r of a
\* unit of incarnation i.  A move copies it.  Incarnations start at 1; 0
\* belongs to no placement, no unit and no lineage.
NoLineage == <<0, 0>>
NoPlacement == [node |-> NoMachine, inc |-> 0, carried |-> NoMove]
NotMoving == [id |-> NoMove, to |-> NoMachine]
NoUnit == [inc |-> 0, frozenFor |-> NoMove, count |-> 0, lineage |-> NoLineage]
NoHeld == [moveId |-> NoMove, count |-> 0, lineage |-> NoLineage]

\* No change of voters is half done.  A voter set is never empty, so the
\* empty set cannot be mistaken for one (State::replaced_voters is None).
NoChange == {}

Counts == 0..MaxCount
MoveIds == 1..MaxMoves

Lineages == (Nat \ {0}) \X Nat
Placements ==
    {NoPlacement} \cup [node : Machines, inc : Nat \ {0}, carried : {NoMove} \cup MoveIds]
Movings == {NotMoving} \cup [id : MoveIds, to : Machines]
Units ==
    {NoUnit} \cup [inc : Nat \ {0}, frozenFor : {NoMove} \cup MoveIds,
                   count : Counts, lineage : Lineages]
Helds == {NoHeld} \cup [moveId : MoveIds, count : Counts, lineage : Lineages]
Copies == [app : Apps, id : MoveIds, to : Machines, count : Counts, lineage : Lineages]

\* A value of the placements and the moves in progress.
AppState == [placement : [Apps -> Placements], moving : [Apps -> Movings]]

\* The current value of the record: what the leader reads.
placement == log[Len(log)].placement
moving == log[Len(log)].moving

\* What machine m believes the record says.
View(m) == log[view[m]]

Min(s) == CHOOSE x \in s : \A y \in s : x <= y
Max(x, y) == IF x >= y THEN x ELSE y

\* m runs a unit of a that is not frozen: one that can answer.
Unfrozen(m, a) == unit[m][a] # NoUnit /\ unit[m][a].frozenFor = NoMove

\* The rule by which the code admits a request (crates/machine/src/ingress.rs):
\* m's view places a here, under the incarnation of the unit m runs.  Serve's
\* guard; AnswersByView states the same rule on its own.
Admitted(m, a) ==
    /\ View(m).placement[a].node = m
    /\ View(m).placement[a].inc = unit[m][a].inc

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
    /\ restarts \in 0..MaxRestarts
    /\ continued \in [Apps -> {NoLineage} \cup Lineages]
    /\ answered \in [Apps -> Counts]
    /\ draining \subseteq Machines
    /\ Cardinality(draining) <= MaxDrains
    /\ finished \subseteq draining \cap down

\* More than half of the machines in s are alive.
MajorityAlive(s) == 2 * Cardinality(s \cap alive) > Cardinality(s)

\* The record can change: a majority of the voters is alive, and a majority
\* of the replaced voters too while a change of voters is half done.
CanCommit ==
    /\ MajorityAlive(voters)
    /\ replaced # NoChange => MajorityAlive(replaced)

\* The voter sets in force: the voters, and the replaced voters too while a
\* change of voters is half done.
VoterSets == IF replaced = NoChange THEN {voters} ELSE {voters, replaced}

\* m may stop voting: in every voter set in force that holds m, the other
\* voters in `counted` are a majority of the set (State::can_stop_voting).
CanStopVoting(m, counted) ==
    \A s \in VoterSets : m \in s => 2 * Cardinality((s \ {m}) \cap counted) > Cardinality(s)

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
    /\ restarts = 0
    /\ continued = [a \in Apps |-> NoLineage]
    /\ answered = [a \in Apps |-> 0]
    /\ draining = {}
    /\ finished = {}

-----------------------------------------------------------------------------
(* The record: apps, placements and moves *)

\* The history: a's placement now continues lineage l, from which no client
\* has been answered yet.
Continue(a, l) ==
    /\ continued' = [continued EXCEPT ![a] = l]
    /\ answered' = [answered EXCEPT ![a] = 0]

\* An operator deploys an app.  A new app starts with no placement.
\* Deploying a placed app again gives it a new incarnation on the same
\* machine with nothing carried, and ends its move: its units start fresh,
\* a new lineage.
Deploy(a) ==
    /\ CanCommit
    /\ IF a \notin deployed
       THEN /\ deployed' = deployed \cup {a}
            /\ UNCHANGED <<incarnations, log, redeploys, continued, answered>>
       ELSE /\ placement[a] # NoPlacement
            /\ redeploys < MaxRedeploys
            /\ incarnations' = [incarnations EXCEPT ![a] = @ + 1]
            /\ Commit([placement EXCEPT ![a] = [node |-> @.node,
                                                inc |-> incarnations'[a],
                                                carried |-> NoMove]],
                      [moving EXCEPT ![a] = NotMoving])
            /\ redeploys' = redeploys + 1
            /\ Continue(a, <<incarnations'[a], 0>>)
            /\ UNCHANGED deployed
    /\ UNCHANGED <<alive, voters, down, moves, view, unit, held, copies,
                   replaced, crashes, suspicions, restarts>>
    /\ UNCHANGED drainVars

\* The leader places an app that has no placement on a machine that is not
\* marked down and not draining, under a new incarnation.  The machine need
\* not be a voter, and need not be alive: the leader cannot know about a
\* crash it has not detected yet.  Any eligible machine may be chosen, which
\* covers every placement policy.  The unit starts fresh there, a new
\* lineage.
Place(a, m) ==
    /\ CanCommit
    /\ a \in deployed
    /\ placement[a] = NoPlacement
    /\ m \notin down
    /\ m \notin draining
    /\ incarnations' = [incarnations EXCEPT ![a] = @ + 1]
    /\ Commit([placement EXCEPT ![a] = [node |-> m, inc |-> incarnations'[a], carried |-> NoMove]],
              moving)
    /\ Continue(a, <<incarnations'[a], 0>>)
    /\ UNCHANGED <<alive, voters, down, deployed, moves, view, unit, held, copies,
                   replaced, crashes, suspicions, redeploys, restarts>>
    /\ UNCHANGED drainVars

\* An operator moves a placed app to another machine that is not marked
\* down and not draining.  One move at a time in the whole mainframe
\* (MOVES_AT_ONCE).  The app's own machine may be draining: this is how a
\* unit leaves a draining machine.
BeginMove(a, m) ==
    /\ CanCommit
    /\ placement[a] # NoPlacement
    /\ placement[a].node # m
    /\ m \notin down
    /\ m \notin draining
    /\ \A b \in Apps : moving[b] = NotMoving
    /\ moves < MaxMoves
    /\ moves' = moves + 1
    /\ Commit(placement, [moving EXCEPT ![a] = [id |-> moves', to |-> m]])
    /\ UNCHANGED <<alive, voters, down, deployed, incarnations, view, unit, held,
                   copies, replaced, crashes, suspicions, redeploys, restarts,
                   continued, answered>>
    /\ UNCHANGED drainVars

\* The source proposes completing the move once the target holds its copy
\* (the target's acknowledgement).  The app is placed on the target under a
\* new incarnation, carrying the move.  The lineage goes on, and with it the
\* highest count answered from it.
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
    /\ UNCHANGED <<alive, voters, down, deployed, moves, view, unit, held, copies,
                   replaced, crashes, suspicions, redeploys, restarts, continued,
                   answered>>
    /\ UNCHANGED drainVars

\* A move is given up: a step failed, or the leader's time limit passed.
\* It may happen at any time while the move is in progress.  The placement
\* is left alone.
AbortMove(a, id) ==
    /\ CanCommit
    /\ id # NoMove
    /\ moving[a].id = id
    /\ Commit(placement, [moving EXCEPT ![a] = NotMoving])
    /\ UNCHANGED <<alive, voters, down, deployed, incarnations, moves, view, unit,
                   held, copies, replaced, crashes, suspicions, redeploys, restarts,
                   continued, answered>>
    /\ UNCHANGED drainVars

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
                   copies, replaced, crashes, suspicions, redeploys, restarts,
                   continued, answered>>
    /\ UNCHANGED drainVars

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
                            count |-> 0, lineage |-> <<p.inc, 0>>],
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
                   copies, replaced, crashes, suspicions, redeploys, restarts,
                   continued, answered>>
    /\ UNCHANGED drainVars

\* A running unit that is not frozen answers a request, and its count
\* increases: the client is answered with the new count.  With ServeByView
\* it answers only when Admitted, as the code does.  The history records
\* the count answered when the unit's state is of the lineage a's placement
\* continues; a machine still answering from another (one wrongly marked
\* down, or one that has not yet aligned with a redeploy) is not counted.
Serve(m, a) ==
    /\ m \in alive
    /\ Unfrozen(m, a)
    /\ ServeByView => Admitted(m, a)
    /\ unit[m][a].count < MaxCount
    /\ unit' = [unit EXCEPT ![m][a].count = @ + 1]
    /\ answered' = IF unit[m][a].lineage = continued[a]
                   THEN [answered EXCEPT ![a] = Max(@, unit'[m][a].count)]
                   ELSE answered
    /\ UNCHANGED <<alive, voters, down, deployed, incarnations, moves, log, view,
                   held, copies, replaced, crashes, suspicions, redeploys, restarts,
                   continued>>
    /\ UNCHANGED drainVars

\* A unit that can answer dies on its machine (a trap, a request stuck past
\* its deadline, memory exhausted), and the machine starts it again from
\* nothing under the same incarnation.  Its state is lost: it begins a new
\* lineage, named by the number of this restart.  When the unit runs the
\* record's current incarnation, the placement continues the new lineage.
\* A frozen unit runs nothing, so it cannot die this way.
Restart(m, a) ==
    /\ m \in alive
    /\ Unfrozen(m, a)
    /\ restarts < MaxRestarts
    /\ restarts' = restarts + 1
    /\ unit' = [unit EXCEPT ![m][a].count = 0,
                            ![m][a].lineage = <<unit[m][a].inc, restarts'>>]
    /\ IF unit[m][a].inc = placement[a].inc
       THEN Continue(a, unit'[m][a].lineage)
       ELSE UNCHANGED <<continued, answered>>
    /\ UNCHANGED <<alive, voters, down, deployed, incarnations, moves, log, view,
                   held, copies, replaced, crashes, suspicions, redeploys>>
    /\ UNCHANGED drainVars

-----------------------------------------------------------------------------
(* Carrying a move out *)

\* The source, seeing a move of a unit it runs under the placement's
\* incarnation, freezes it for that move.  Only a unit that is not frozen:
\* a unit still frozen for a move that was aborted is resumed by Align
\* before a later move can freeze it, as in the code, where a move is due
\* only for a unit that is not frozen and a capture refuses a frozen one.
Freeze(m, a) ==
    /\ m \in alive
    /\ LET v == View(m)
           u == unit[m][a]
       IN /\ v.moving[a] # NotMoving
          /\ v.placement[a].node = m
          /\ u # NoUnit
          /\ u.inc = v.placement[a].inc
          /\ u.frozenFor = NoMove
          /\ unit' = [unit EXCEPT ![m][a].frozenFor = v.moving[a].id]
    /\ UNCHANGED <<alive, voters, down, deployed, incarnations, moves, log, view,
                   held, copies, replaced, crashes, suspicions, redeploys, restarts,
                   continued, answered>>
    /\ UNCHANGED drainVars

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
                   unit, held, replaced, crashes, suspicions, redeploys, restarts,
                   continued, answered>>
    /\ UNCHANGED drainVars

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
                   unit, copies, replaced, crashes, suspicions, redeploys, restarts,
                   continued, answered>>
    /\ UNCHANGED drainVars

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
                   suspicions, redeploys, restarts, continued, answered>>
    /\ UNCHANGED drainVars

\* The shared effect of Detect, Suspect and FinishDrain: the record marks m
\* down, clears every placement on it, and ends every move to it or from
\* it.  A machine that drained stays in draining: its record keeps the drain.
MarkDown(m) ==
    /\ CanCommit
    /\ m \notin down
    /\ down' = down \cup {m}
    /\ Commit([a \in Apps |-> IF placement[a].node = m THEN NoPlacement ELSE placement[a]],
              [a \in Apps |-> IF placement[a].node = m \/ moving[a].to = m
                              THEN NotMoving
                              ELSE moving[a]])

\* The leader marks a dead machine down.  This is the correct case.  A
\* draining machine is detected as any other.
Detect(m) ==
    /\ m \notin alive
    /\ MarkDown(m)
    /\ UNCHANGED <<alive, voters, deployed, incarnations, moves, view, unit, held,
                   copies, replaced, crashes, suspicions, redeploys, restarts,
                   continued, answered>>
    /\ UNCHANGED drainVars

\* The leader marks a live machine down: it was silent for too long.
Suspect(m) ==
    /\ m \in alive
    /\ suspicions < MaxSuspicions
    /\ MarkDown(m)
    /\ suspicions' = suspicions + 1
    /\ UNCHANGED <<alive, voters, deployed, incarnations, moves, view, unit, held,
                   copies, replaced, crashes, redeploys, restarts, continued,
                   answered>>
    /\ UNCHANGED drainVars

\* A live machine that is marked down stops, losing what it was running.
\* In the implementation it stops when it sees itself marked down, or when
\* it has not heard from the mainframe for longer than its serving lease,
\* which is shorter than the grace period.  Not counted as a crash.
SelfStop(m) ==
    /\ m \in alive
    /\ m \in down
    /\ Halt(m)
    /\ UNCHANGED <<voters, down, deployed, incarnations, moves, copies, replaced,
                   crashes, suspicions, redeploys, restarts, continued, answered>>
    /\ UNCHANGED drainVars

-----------------------------------------------------------------------------
(* Draining *)

\* A machine that is not marked down and not draining starts to drain: an
\* operator decommissions it.  Any move towards it ends; a move away from
\* it goes on.  It keeps its units, its view and its vote.  It is refused
\* when the other voters neither down nor draining would not be a majority:
\* the mainframe must not count on a voter that is leaving.
Drain(m) ==
    /\ CanCommit
    /\ m \notin down
    /\ m \notin draining
    /\ CanStopVoting(m, Machines \ (down \cup draining))
    /\ Cardinality(draining) < MaxDrains
    /\ draining' = draining \cup {m}
    /\ Commit(placement, [a \in Apps |-> IF moving[a].to = m THEN NotMoving ELSE moving[a]])
    /\ UNCHANGED <<alive, voters, down, deployed, incarnations, moves, view, unit,
                   held, copies, replaced, crashes, suspicions, redeploys, restarts,
                   continued, answered, finished>>

\* A draining machine is marked down once the record shows nothing placed on
\* it and no move to it or from it (a move from it is of a unit placed on
\* it).  The guard reads the record as the command applies, not the view of
\* the machine that proposed it.  It may apply after the machine has died;
\* its effect is then Detect's.  It is refused while the other voters not
\* marked down would not be a majority: a voter that is down and not yet
\* replaced must be replaced first.
FinishDrain(m) ==
    /\ m \in draining
    /\ \A a \in Apps : placement[a].node # m /\ moving[a].to # m
    /\ CanStopVoting(m, Machines \ down)
    /\ MarkDown(m)
    /\ finished' = finished \cup {m}
    /\ UNCHANGED <<alive, voters, deployed, incarnations, moves, view, unit, held,
                   copies, replaced, crashes, suspicions, redeploys, restarts,
                   continued, answered, draining>>

-----------------------------------------------------------------------------
(* Who votes *)

\* The leader starts swapping voter d, which is marked down and not alive,
\* for s, which is not a voter, not marked down and not draining: the
\* implementation takes only a machine that is up.  It requires that d has
\* stopped acknowledging the leader, which is what the leader can see of
\* "not alive".  s need not be alive: the leader last heard from it a
\* moment ago and it may have died since.
Replace(d, s) ==
    /\ CanCommit
    /\ replaced = NoChange
    /\ d \in voters
    /\ d \in down
    /\ d \notin alive
    /\ s \notin voters
    /\ s \notin down
    /\ s \notin draining
    /\ replaced' = voters
    /\ voters' = (voters \ {d}) \cup {s}
    /\ UNCHANGED <<alive, down, deployed, incarnations, moves, log, view, unit, held,
                   copies, crashes, suspicions, redeploys, restarts, continued,
                   answered>>
    /\ UNCHANGED drainVars

\* The leader starts adding two non-voters at once, neither marked down nor
\* draining.  As with Replace, they need not be alive.
Grow(s1, s2) ==
    /\ CanCommit
    /\ replaced = NoChange
    /\ voters \cap down = {}
    /\ s1 # s2
    /\ {s1, s2} \cap (voters \cup down \cup draining) = {}
    /\ replaced' = voters
    /\ voters' = voters \cup {s1, s2}
    /\ UNCHANGED <<alive, down, deployed, incarnations, moves, log, view, unit, held,
                   copies, crashes, suspicions, redeploys, restarts, continued,
                   answered>>
    /\ UNCHANGED drainVars

\* The leader completes a change of voters.  CanCommit here means both the
\* old and the new majority.
Finish ==
    /\ CanCommit
    /\ replaced # NoChange
    /\ replaced' = NoChange
    /\ UNCHANGED <<alive, voters, down, deployed, incarnations, moves, log, view,
                   unit, held, copies, crashes, suspicions, redeploys, restarts,
                   continued, answered>>
    /\ UNCHANGED drainVars

\* Nothing removes a voter without putting another in its place.  A down
\* voter with no replacement stays a voter: with three voters and one dead,
\* dropping it gains nothing, and after a false alarm it would throw away
\* the mainframe's spare.

-----------------------------------------------------------------------------

Next ==
    \/ \E a \in Apps : Deploy(a)
    \/ \E a \in Apps, m \in Machines :
        \/ Place(a, m) \/ BeginMove(a, m)
        \/ Align(m, a) \/ Serve(m, a) \/ Restart(m, a) \/ Freeze(m, a) \/ Send(m, a)
    \/ \E a \in Apps, id \in MoveIds : CompleteMove(a, id) \/ AbortMove(a, id)
    \/ \E m \in Machines, c \in copies : Accept(m, c)
    \/ \E m \in Machines : Observe(m) \/ Crash(m) \/ Detect(m) \/ Suspect(m) \/ SelfStop(m)
    \/ \E m \in Machines : Drain(m) \/ FinishDrain(m)
    \/ \E d, s \in Machines : Replace(d, s) \/ Grow(d, s)
    \/ Finish

Spec == Init /\ [][Next]_vars

\* Fairness is on the leader's and the machines' own duties, never on the
\* environment (Crash, Suspect, Restart), the operator (Deploy, BeginMove,
\* Drain) or the clients (Serve), and not on Grow, which the implementation
\* may decline to do forever.  FinishDrain is not fair either: nothing here
\* moves a draining machine's units off it, so a drain need not finish.
\*
\* Weak fairness is enough for each of them.  Once CanCommit is false it
\* stays false, because machines never come back, so no duty that needs it
\* can be enabled again and again by CanCommit flickering.  Every other way
\* a duty is disabled is either doing it, or a step that can happen only
\* finitely often (Crash, Suspect, Restart, Deploy, BeginMove and Drain are
\* bounded, down, draining and the voters only grow, and a view only moves
\* forward).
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
\* that is not marked down and not draining.
OneMoveAtATime ==
    \A a \in Apps : moving[a] # NotMoving =>
        /\ placement[a] # NoPlacement
        /\ placement[a].node # moving[a].to
        /\ moving[a].to \notin down
        /\ moving[a].to \notin draining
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

\* No two machines can both answer for a under the same incarnation, or
\* from states that descend from the same start.  The second part is what
\* a move must not break: the source and the target must never both be
\* unfrozen.
NoFork ==
    \A a \in Apps, m1, m2 \in Machines :
        (m1 # m2 /\ Unfrozen(m1, a) /\ Unfrozen(m2, a)) =>
            /\ unit[m1][a].inc # unit[m2][a].inc
            /\ unit[m1][a].lineage # unit[m2][a].lineage

\* A unit that can answer under the record's current incarnation of a runs
\* the lineage a's placement continues, and has a count at least the
\* highest any client was answered from it, across every move since that
\* lineage began.  A lineage begins only where the placement is set afresh
\* (a first placement, a deploy again, a placement after a machine is
\* marked down) and at a Restart; a move or anything else that loses the
\* state breaks it.
Continuity ==
    \A a \in Apps, m \in Machines :
        (Unfrozen(m, a) /\ unit[m][a].inc = placement[a].inc)
            => /\ unit[m][a].lineage = continued[a]
               /\ unit[m][a].count >= answered[a]

\* With ServeByView, a machine answers for a only under the incarnation its
\* own view places on it.  An answer is the one step that raises a unit's
\* count and keeps its incarnation and lineage.  The rule is stated here
\* again rather than through Admitted, so that a Serve whose guard is
\* weakened does not weaken the property with it.  A property of steps, so
\* a configuration lists it under PROPERTIES.
AnswersByView ==
    [][\A m \in Machines, a \in Apps :
          (/\ unit[m][a] # NoUnit
           /\ unit'[m][a].inc = unit[m][a].inc
           /\ unit'[m][a].lineage = unit[m][a].lineage
           /\ unit'[m][a].count > unit[m][a].count)
              => /\ View(m).placement[a].node = m
                 /\ View(m).placement[a].inc = unit[m][a].inc]_vars

\* A machine never goes down by FinishDrain while a unit is placed on it or
\* a move goes to it or from it: a drain marks down only a machine that has
\* nothing left to lose.  Stated on the record before the step, apart from
\* FinishDrain's guard, so that a weaker guard does not weaken it.  A
\* property of steps, so a configuration lists it under PROPERTIES.
FinishDrainLeavesNothing ==
    [][\A m \in finished' \ finished, a \in Apps :
          /\ placement[a].node # m
          /\ moving[a].to # m
          /\ moving[a] # NotMoving => placement[a].node # m]_vars

\* Drains alone never take a majority from the voters: in every voter set
\* in force, the voters that never drained are a majority.  A failure does
\* not break it, as a failed voter never drained; it is what Drain's guard
\* keeps, and Replace and Grow, which take only machines that are up.
DrainsLeaveAMajority ==
    \A s \in VoterSets : 2 * Cardinality(s \ draining) > Cardinality(s)

\* A machine goes down by FinishDrain only if, in every voter set in force
\* that holds it, the voters not marked down after the step are a majority:
\* a drain never retires a voter while too many others are down.  Stated
\* on the record around the step, apart from FinishDrain's guard, so that a
\* weaker guard does not weaken it.  A property of steps, so a
\* configuration lists it under PROPERTIES.
FinishDrainKeepsAMajority ==
    [][\A m \in finished' \ finished, s \in VoterSets :
          m \in s => 2 * Cardinality(s \ down') > Cardinality(s)]_vars

-----------------------------------------------------------------------------
(* Liveness *)

\* The record can change and some machine can still take a unit: one that
\* is alive, not marked down and not draining.
Healthy == CanCommit /\ (alive \ (down \cup draining)) # {}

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
