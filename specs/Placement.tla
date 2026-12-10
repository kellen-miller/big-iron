----------------------------- MODULE Placement -----------------------------
(***************************************************************************)
(* Placement of app units on machines, restart after a machine fails, and  *)
(* the change of voters that follows.                                      *)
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
(* `alive` is the environment's truth.  The leader never reads it: a dead  *)
(* machine stays eligible until it is detected, and a live machine that    *)
(* was silent for too long can be marked down by mistake (Suspect).        *)
(*                                                                         *)
(* Not a safety property: two machines may run the same unit for a while.  *)
(* When a live machine is wrongly marked down, its unit is placed and      *)
(* started elsewhere while the old machine still runs it, until SelfStop.  *)
(* Units are stateless, so this is allowed.                                *)
(*                                                                         *)
(* Left out on purpose: consensus itself, networking and time.  "Silent    *)
(* for longer than the grace period" is a choice the model makes.          *)
(* Machines never come back, so a mainframe that loses CanCommit is        *)
(* stranded for good.  Joining is not modelled: every machine is a member  *)
(* from the start.  The implementation's choice of the least loaded        *)
(* machine and its requirement that every voter acknowledged recently      *)
(* before growing are left out; both only remove behaviours.  The model    *)
(* stops once the bounds are used up and every duty is done; that is       *)
(* correct, so the model configurations turn deadlock checking off.        *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets

CONSTANTS
    Machines,       \* every machine; all are members from the start
    InitialVoters,  \* the voters the mainframe starts with
    Apps,           \* the apps an operator may deploy
    MaxCrashes,     \* bound on crashes; keeps the model finite
    MaxSuspicions   \* bound on false alarms; keeps the model finite

ASSUME MachinesAssumption == IsFiniteSet(Machines) /\ Machines # {}
ASSUME InitialVotersAssumption ==
    /\ InitialVoters \subseteq Machines
    /\ Cardinality(InitialVoters) % 2 = 1
ASSUME AppsAssumption == IsFiniteSet(Apps)
ASSUME MaxCrashesAssumption == MaxCrashes \in Nat
ASSUME MaxSuspicionsAssumption == MaxSuspicions \in Nat

VARIABLES
    alive,      \* the machines that are really running; the leader never reads it
    voters,     \* the machines the record lists as voters
    down,       \* the machines the record has marked down
    deployed,   \* the apps that have been deployed
    placement,  \* placement[a]: the machine a's unit is placed on, or NoMachine
    running,    \* running[m]: the apps whose unit m is actually running
    replaced,   \* the voters being replaced by a half-done change, or NoChange
    crashes,    \* number of Crash steps so far
    suspicions  \* number of Suspect steps so far

vars == <<alive, voters, down, deployed, placement, running, replaced, crashes, suspicions>>

\* An app that is not placed, including one that is not deployed yet.
NoMachine == "none"

\* No change of voters is half done.  A voter set is never empty, so the
\* empty set cannot be mistaken for one (State::replaced_voters is None).
NoChange == {}

TypeOK ==
    /\ alive \subseteq Machines
    /\ voters \subseteq Machines
    /\ down \subseteq Machines
    /\ deployed \subseteq Apps
    /\ placement \in [Apps -> Machines \cup {NoMachine}]
    /\ \A a \in Apps \ deployed : placement[a] = NoMachine
    /\ running \in [Machines -> SUBSET Apps]
    /\ replaced \subseteq Machines
    /\ crashes \in 0..MaxCrashes
    /\ suspicions \in 0..MaxSuspicions

\* More than half of the machines in s are alive.
MajorityAlive(s) == 2 * Cardinality(s \cap alive) > Cardinality(s)

\* The record can change: a majority of the voters is alive, and a majority
\* of the replaced voters too while a change of voters is half done.
CanCommit ==
    /\ MajorityAlive(voters)
    /\ replaced # NoChange => MajorityAlive(replaced)

Init ==
    /\ alive = Machines
    /\ voters = InitialVoters
    /\ down = {}
    /\ deployed = {}
    /\ placement = [a \in Apps |-> NoMachine]
    /\ running = [m \in Machines |-> {}]
    /\ replaced = NoChange
    /\ crashes = 0
    /\ suspicions = 0

-----------------------------------------------------------------------------
(* Apps and their units *)

\* An operator deploys an app.  It starts with no placement.
Deploy(a) ==
    /\ CanCommit
    /\ a \notin deployed
    /\ deployed' = deployed \cup {a}
    /\ UNCHANGED <<alive, voters, down, placement, running, replaced, crashes, suspicions>>

\* The leader places an app that has no placement on a machine that is not
\* marked down.  The machine need not be a voter, and need not be alive: the
\* leader cannot know about a crash it has not detected yet.  Any eligible
\* machine may be chosen, which covers every placement policy.
Place(a, m) ==
    /\ CanCommit
    /\ a \in deployed
    /\ placement[a] = NoMachine
    /\ m \notin down
    /\ placement' = [placement EXCEPT ![a] = m]
    /\ UNCHANGED <<alive, voters, down, deployed, running, replaced, crashes, suspicions>>

\* A live machine starts the unit placed on it.
Start(m, a) ==
    /\ m \in alive
    /\ placement[a] = m
    /\ a \notin running[m]
    /\ running' = [running EXCEPT ![m] = @ \cup {a}]
    /\ UNCHANGED <<alive, voters, down, deployed, placement, replaced, crashes, suspicions>>

\* A live machine stops a unit that is no longer placed on it.
Stop(m, a) ==
    /\ m \in alive
    /\ a \in running[m]
    /\ placement[a] # m
    /\ running' = [running EXCEPT ![m] = @ \ {a}]
    /\ UNCHANGED <<alive, voters, down, deployed, placement, replaced, crashes, suspicions>>

-----------------------------------------------------------------------------
(* Failure *)

\* A live machine stops and loses everything it was running.
Crash(m) ==
    /\ m \in alive
    /\ crashes < MaxCrashes
    /\ alive' = alive \ {m}
    /\ running' = [running EXCEPT ![m] = {}]
    /\ crashes' = crashes + 1
    /\ UNCHANGED <<voters, down, deployed, placement, replaced, suspicions>>

\* The shared effect of Detect and Suspect: the record marks m down and
\* clears every placement on it.
MarkDown(m) ==
    /\ CanCommit
    /\ m \notin down
    /\ down' = down \cup {m}
    /\ placement' = [a \in Apps |-> IF placement[a] = m THEN NoMachine ELSE placement[a]]

\* The leader marks a dead machine down.  This is the correct case.
Detect(m) ==
    /\ m \notin alive
    /\ MarkDown(m)
    /\ UNCHANGED <<alive, voters, deployed, running, replaced, crashes, suspicions>>

\* The leader marks a live machine down: it was silent for too long.
Suspect(m) ==
    /\ m \in alive
    /\ suspicions < MaxSuspicions
    /\ MarkDown(m)
    /\ suspicions' = suspicions + 1
    /\ UNCHANGED <<alive, voters, deployed, running, replaced, crashes>>

\* A live machine that is marked down stops, losing what it was running.
\* In the implementation it stops when it sees itself marked down, or when
\* it has not heard from the mainframe for longer than its serving lease,
\* which is shorter than the grace period.  Not counted as a crash.
SelfStop(m) ==
    /\ m \in alive
    /\ m \in down
    /\ alive' = alive \ {m}
    /\ running' = [running EXCEPT ![m] = {}]
    /\ UNCHANGED <<voters, down, deployed, placement, replaced, crashes, suspicions>>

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
    /\ UNCHANGED <<alive, down, deployed, placement, running, crashes, suspicions>>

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
    /\ UNCHANGED <<alive, down, deployed, placement, running, crashes, suspicions>>

\* The leader completes a change of voters.  CanCommit here means both the
\* old and the new majority.
Finish ==
    /\ CanCommit
    /\ replaced # NoChange
    /\ replaced' = NoChange
    /\ UNCHANGED <<alive, voters, down, deployed, placement, running, crashes, suspicions>>

\* Nothing removes a voter without putting another in its place.  A down
\* voter with no replacement stays a voter: with three voters and one dead,
\* dropping it gains nothing, and after a false alarm it would throw away
\* the mainframe's spare.

-----------------------------------------------------------------------------

Next ==
    \/ \E a \in Apps : Deploy(a)
    \/ \E a \in Apps, m \in Machines : Place(a, m) \/ Start(m, a) \/ Stop(m, a)
    \/ \E m \in Machines : Crash(m) \/ Detect(m) \/ Suspect(m) \/ SelfStop(m)
    \/ \E d, s \in Machines : Replace(d, s) \/ Grow(d, s)
    \/ Finish

Spec == Init /\ [][Next]_vars

\* Fairness is on the leader's and the machines' own duties, never on the
\* environment (Crash, Suspect) or the operator (Deploy), and not on Grow,
\* which the implementation may decline to do forever.
\*
\* Weak fairness is enough for each of them, unlike HomeStart in
\* PageCoherence.  Once CanCommit is false it stays false, because machines
\* never come back, so no duty that needs it can be enabled again and again
\* by CanCommit flickering.  Every other way a duty is disabled is either
\* doing it, or a step that can happen only finitely often (Crash and
\* Suspect are bounded, and down, Deploy and the voters only grow).
\*
\* - Place is fair per app, over any machine: the property is that the app
\*   gets some placement, not a particular one.
\* - Start and Stop are each machine's reconciliation loop.
\* - Detect is the leader's failure detection.
\* - SelfStop is the machine's reaction to being marked down, backed by its
\*   serving lease.
\* - Replace is fair over any pair: a dead voter is eventually swapped for
\*   some non-voter.
\* - Finish is the first rule of membership::next_change.  Without it a
\*   change of voters can stay half done forever.
Fairness ==
    /\ \A a \in Apps : WF_vars(\E m \in Machines : Place(a, m))
    /\ \A m \in Machines :
        /\ \A a \in Apps : WF_vars(Start(m, a)) /\ WF_vars(Stop(m, a))
        /\ WF_vars(Detect(m))
        /\ WF_vars(SelfStop(m))
    /\ WF_vars(\E d, s \in Machines : Replace(d, s))
    /\ WF_vars(Finish)

FairSpec == Spec /\ Fairness

-----------------------------------------------------------------------------
(* Safety *)

\* Every placed app's machine is not marked down.
PlacedOnEligible ==
    \A a \in Apps : placement[a] # NoMachine => placement[a] \notin down

\* A machine that is not alive runs nothing.
RunningOnlyOnLive == \A m \in Machines \ alive : running[m] = {}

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

-----------------------------------------------------------------------------
(* Liveness *)

\* The record can change and some machine can still take a unit.
Healthy == CanCommit /\ (alive \ down) # {}

\* a is placed on a live machine that is running it.
Serving(a) == placement[a] \in alive /\ a \in running[placement[a]]

\* If the mainframe stays healthy, every deployed app is served again.
AppsServed == (<>[]Healthy) => \A a \in Apps : [](a \in deployed => <>Serving(a))

\* If the mainframe stays healthy, a change of voters does not stay half
\* done.
ChangesFinish == (<>[]Healthy) => []<>(replaced = NoChange)

=============================================================================
