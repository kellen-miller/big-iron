# Specifications

TLA+ specifications of Big Iron's distributed protocols. A specification
describes a design, and the TLC model checker explores every behaviour of a
small instance of it. It does not check the Rust code: tests have to tie the
implementation to the specification.

## Run the checks

```sh
specs/check
```

This needs Java 11 or later. The first run downloads the pinned TLA+ tools jar,
verifies its checksum, and caches it under `~/.cache/big-iron/tla-tools`. CI
runs the same script on every pull request.

To check one model by hand, run TLC from this directory:

```sh
java -cp ~/.cache/big-iron/tla-tools/v1.7.4/tla2tools.jar tlc2.TLC \
  -config MCPlacement.safety.cfg MCPlacement.tla
```

When a check fails, TLC prints the shortest behaviour that breaks the property.

## What is specified

| Specification | Protocol | Checked |
| --- | --- | --- |
| `Placement.tla` | Placing app units on machines, restarting them after a machine fails, moving a unit with its state, draining a machine before it goes down, and changing the voters | Units placed only on machines not marked down, one move at a time across all apps and never towards a draining machine, nothing running on a dead machine, down is forever, odd voters, replacing a voter never strands the mainframe, growing strands it only if both new voters die, no two machines answer from the same state (`NoFork`), a unit that continues a placement never falls below a count a client was answered, across any number of moves (`Continuity`), a machine that serves as the code admits answers only for the incarnation its own view shows (`AnswersByView`), a drain marks a machine down only when nothing is placed on it or moving to or from it (`FinishDrainLeavesNothing`), drains alone never take a majority from the voters (`DrainsLeaveAMajority`), a drain finishes only while the voters not down stay a majority (`FinishDrainKeepsAMajority`); while the mainframe stays healthy every deployed app is served again, a change of voters finishes and a move finishes |

`Placement` does not model consensus, networking or time. The replicated state
is one record that changes atomically, and only while a majority of the voters
is alive (`CanCommit`), and of the replaced voters too while a change of voters
is half done. Machines never come back, and joining is not modelled. The model
stops once its bounds are used up and every duty is done, which is correct, so
its configurations turn deadlock checking off.

### Views

No machine reads the current record. The part of it that says what runs where
(each app's placement and its move in progress) is kept as `log`, the list of
its values since the oldest one a live machine still sees. `view[m]` is the
index of the value machine `m` acts on. `Observe(m)` moves the view to any
later value, so a machine sees the record late and can skip values. Values no
live machine can still observe are dropped and the views renumbered, which
keeps equal states equal and removes no behaviour. A step that leaves the
placements and moves unchanged adds no value.

### Units that keep state

A placement is `[node, inc, carried]`: the machine, an incarnation that is new
each time the placement is set (`Place`, deploying again, `CompleteMove`), and
the move that set it, if one did. A unit's state is a small counter, `count`.
Per machine and app, `unit[m][a]` is the running unit
`[inc, frozenFor, count, lineage]` and `held[m][a]` a frozen copy
`[moveId, count, lineage]` received for a move. `lineage` names the start the
state descends from: `<<i, 0>>` for a fresh load under incarnation `i`,
`<<i, r>>` for restart number `r` of a unit of incarnation `i`. A move copies
it; a fresh load or a restart begins a new one.

`Align(m, a)` is the local rule, read from the view and the machine's own units
only. Placed here: keep a running unit of the placement's incarnation, and
resume it if it is frozen for a move that is not in progress; else adopt a held
copy whose move is the placement's `carried`; else drop both and start fresh.
Not placed here: drop the running unit, and keep a held copy only while its move
is in progress towards this machine.

`Serve(m, a)` lets a running unit that is not frozen answer, and its count
increases: the client is answered with the new count. By default it answers
whatever its machine's view says, which only adds behaviours, so `NoFork` and
`Continuity` hold for any stricter rule. With the constant `ServeByView` it
answers only as the code admits a request (`Admitted(m, a)`): the machine's view
places the app here under the incarnation of the unit that runs it.

`Restart(m, a)` is a unit that dies on its machine, by a trap, a request stuck
past its deadline or memory exhausted, and is started again from nothing under
the same incarnation. It begins a new lineage. It is the one accepted way for a
placement that continues to lose its state, and it is an action of its own so
that `Continuity` does not have to allow a loss anywhere else.

A move: `BeginMove(a, m)` (the app is placed elsewhere, `m` is not marked down,
no move in progress anywhere); the source, seeing it, freezes its unit
(`Freeze`) and sends a copy (`Send`), which stays in flight and may arrive late
or twice. `Freeze` takes only a unit that is not frozen: one still frozen for a
move that was aborted is resumed by `Align` before a later move can freeze it,
so one freeze is never relabelled as another. The code cannot do otherwise: a
move is due only for a unit that is not frozen (`due` in
`crates/machine/src/moves.rs`), and a capture refuses a frozen unit
(`CaptureError::Frozen` in `crates/units/src/snapshot.rs`). The target holds a copy only if its view shows that move in progress
towards it (`Accept`); `CompleteMove(a, id)` places the app on the target under
a new incarnation, carrying the move, and only once the target holds the copy;
`AbortMove(a, id)` may happen at any time while the move is in progress.
Marking a machine down ends every move to or from it; deploying a placed app
again (`Deploy`) gives it a new incarnation on the same machine and ends its
move.

Two machines may still answer for the same app for a while: after a live
machine is wrongly marked down, the app is placed elsewhere and starts fresh,
while the old machine keeps answering from its own state until it stops itself.
That loses the old machine's state, as any failure does, and is allowed. What is
not allowed is two machines answering under the same incarnation, or from states
that descend from the same start (the same lineage).

### Properties of moves

- `OneMoveAtATime`: at most one move is in progress in the whole mainframe, of
  a placed app, to another machine that is not marked down.
  `MCPlacement.moves-apps.cfg` has two apps, so a move of each can be wanted at
  once.
- `NoFork`: never two machines with a running, unfrozen unit of the same app
  with the same incarnation, or with the same lineage.
- `Continuity`: a running, unfrozen unit of the record's current incarnation
  runs the lineage the placement continues, `continued[a]`, and has a count at
  least `answered[a]`, the highest count any client was answered from that
  lineage. Both are history. A lineage begins where the placement is set afresh
  (`Place`, deploying again; marking a machine down clears its placements, so the
  next `Place` begins one) and at a `Restart` of the unit that runs the current
  incarnation; nothing else begins one. A completed move continues it, and so
  does any number of moves after it. Answers from a unit of another lineage, such
  as a machine still answering after it was wrongly marked down, are not
  counted. The floor is therefore the last answer before the source froze, not
  the count when the move began: a source that sends an older count, or keeps
  answering after its copy is taken, breaks it, as does a target that starts
  fresh.
- `AnswersByView`: with `ServeByView`, a step in which a unit answers (its
  count rises, its incarnation and lineage stay) happens only while its machine's
  view places the app there under the unit's incarnation. A property of steps,
  so it is listed under `PROPERTIES`. It states the rule itself rather than
  through `Admitted`, the guard of `Serve`, so a weaker guard does not weaken the
  property with it. `MCPlacement.moves-apps.cfg` checks it against a machine
  that sees itself replaced, and `MCPlacement.admission.cfg` against a machine
  that sees its app deployed again on it, under a new incarnation, before it
  has replaced its unit; the other models keep the permissive `Serve`.
- `MovesFinish`: while the mainframe stays healthy, a move in progress is
  eventually completed or aborted. It rests on weak fairness of `AbortMove`,
  the leader's time limit.
- `Serving(a)`: some live machine runs a unit of the app's current incarnation
  that is not frozen. `AppsServed` uses it.

### Draining

`Drain(m)` starts draining a machine that is not marked down and not already
draining (`draining`): an operator decommissions it. Any move towards it ends;
a move away from it goes on. The machine keeps running and serving its units,
keeps its vote, and can still crash, be detected or be suspected. `Place` and
`BeginMove` never choose a draining machine; `BeginMove` of a unit placed on
one is how a unit leaves it. `FinishDrain(m)` marks a draining machine down,
with `MarkDown`'s effect, only while the record shows no unit placed on it and
no move to or from it. The guard reads the record when the command applies,
not the view of the machine that proposed it: a machine deciding from its own
view that it is empty can be behind the record (mutation 21 below). A machine
marked down stays in `draining`, as the code keeps the drain's record. The
model leaves out that record (what became of each app), which only the
leader's choice of what to move next and the operator's report read, and the
leader's limit on a drain, which marks the machine down as `Suspect` does.
Nothing makes a drain finish: moving the units off is left to the operator's
`BeginMove`, and neither it nor `FinishDrain` is fair.

Both keep the voters a majority, through `CanStopVoting(m, counted)`: in every
voter set in force that holds `m` (`VoterSets`: the voters, and the replaced
voters while a change is half done), the other voters in `counted` are more
than half the set. `Drain` counts the voters neither down nor draining, so the
mainframe never counts on a voter that is leaving; `FinishDrain` counts the
voters not down, so a drain waits while another voter is down and not yet
replaced. `Replace` and `Grow` take only a machine neither down nor draining,
as `next_change` takes only an `Up` spare. A `Drain` of a machine already
draining or down changes nothing in the code and is left out; a `Drain` of a
joining machine marks it down, and joining is not modelled.

- `OneMoveAtATime` also says that no move in progress goes to a draining
  machine, as the snapshot check does (`check_moves` in
  `crates/mainframe/src/state/consistency.rs`).
- `FinishDrainLeavesNothing`: a step in which a machine goes down by
  `FinishDrain` starts from a record with no unit placed on it and no move to
  or from it. `finished` is history, the machines that went down that way. It
  is stated apart from `FinishDrain`'s guard so that a weaker guard does not
  weaken it, and it is needed: no other property sees a unit's state lost by a
  drain, because a machine marked down loses its units' state by design and
  `Continuity` follows the fresh lineage the next `Place` begins (mutation 20
  passes every other property). A property of steps, under `PROPERTIES`.
- `DrainsLeaveAMajority`: in every voter set in force, the voters that never
  drained are a majority. A failure does not break it, since a failed voter
  never drained. It is what `Drain`'s guard keeps, together with `Replace` and
  `Grow` taking only machines that are up (mutations 23 and 25).
- `FinishDrainKeepsAMajority`: a step in which a machine goes down by
  `FinishDrain` leaves the voters not down a majority of every voter set in
  force that holds it. Stated around the step, apart from the guard. No state
  invariant can take its place: with no failure `Drain`'s guard already keeps
  it, and with failures the voters not down can fall below a majority by
  `Detect` or `Suspect` alone. Without it, removing `FinishDrain`'s guard
  passes every other property (mutation 24).
- A unit that moves off a draining machine keeps its count: that is
  `Continuity`, checked in the drain model at counts to 1, and the move is
  reachable (see below).
- `Healthy` asks for a machine that can still take a unit: alive, not marked
  down and not draining. A mainframe whose every machine is leaving cannot
  place an app.

## Placement and the code

The specification was written before the code; the code follows it.

| Action | Implementation |
| --- | --- |
| `Deploy(a)` | `AppCommand::Deploy` (`crates/mainframe/src/state/apps.rs`); deploying a placed app again gives it a new incarnation |
| `Place(a, m)` | `big_iron_mainframe::placement::decide` and `AppCommand::Place`. The code picks the least loaded machine; the specification allows any machine that is not marked down. |
| `Observe(m)` | the machine's stream of the replicated state |
| `Align(m, a)` | `decide` in `crates/machine/src/local.rs`, the pure local rule, which `Reconciler` carries out: `Step::Keep`, `Resume`, `Adopt`, `Load` and `Retire` are the branches of `LocalRule` |
| `Serve(m, a)` | `Ingress::answer` in `crates/machine/src/ingress.rs`. With `ServeByView` it is `Ingress::look`, which admits a request only when the machine's state places the app here and `Serving::readiness` shows the unit running under that placement's incarnation. A frozen unit's turns are all held by the capture, so it answers nothing. |
| `Restart(m, a)` | the unit's supervisor (`supervise` and `Unit::restart` in `crates/units/src/stateful.rs`): a trap, a request stuck past its deadline or memory exhausted start a fresh instance under the same incarnation; `report_restarts` in `ingress.rs` tells the mainframe with `AppCommand::NoteRestart` |
| `BeginMove`, `CompleteMove`, `AbortMove` | `MoveCommand::Begin`, `Complete` and `Abort`, applied in `crates/mainframe/src/state/moves.rs` (`MOVES_AT_ONCE` is the global guard). `AbortMove` also stands for the leader's time limit (`overdue_moves` in `crates/machine/src/leader.rs`) and for the source giving up. |
| `Freeze(m, a)`, `Send(m, a)` | `Source::transfer` in `crates/machine/src/moves.rs`: the capture freezes the unit, `Local::mark_frozen` tells the reconciler, and `UnitService.Receive` carries the snapshot. `Source::due` starts a move only for a unit recorded as not frozen, and `capture` refuses a frozen unit (`CaptureError::Frozen`): `Freeze`'s guard. |
| `Accept(m, c)` | `Handover::receive` in `crates/machine/src/unit_service.rs`, which restores the snapshot only while the machine's state shows that move in progress towards it, and `Local::hold` |
| `Detect(m)`, `Suspect(m)` | `big_iron_mainframe::failure::suspects` and `MachineCommand::MarkDown`, which also ends the moves to and from the machine (`end_moves`). `Suspect` is a live machine that was silent longer than the grace period. A draining machine is treated as any other. |
| `Drain(m)` | `MachineCommand::Drain` (`crates/mainframe/src/state/machines.rs`), proposed by `bi machine decommission` through `OperatorService.Decommission`. For an `Up` machine, refused unless `State::can_stop_voting` holds counting voters `Up` or `Joining`; then it becomes `Draining`, its record lists the apps placed on it, and a move towards it ends `Superseded`. A `Joining` machine is marked down; a draining or down one is left as it is. `placement::decide` and `AppCommand::Place` skip a draining machine, and `MoveCommand::Begin` towards it is rejected. |
| `FinishDrain(m)` | `MachineCommand::FinishDrain`, proposed by the draining machine itself (`crates/machine/src/drain.rs`): applied only to a `Draining` machine with no move to or from it and no unit placed on it, and only while `State::can_stop_voting` holds counting voters not `Down`, all checked when it applies; then it does what `MarkDown` does and the record of the drain stays. |
| `SelfStop(m)` | the machine's serving lease, shorter than the grace period, and its reaction to seeing itself marked down |
| `Replace(d, s)`, `Grow(s1, s2)`, `Finish` | `big_iron_mainframe::membership::next_change`, which takes only `Up` spares. `Finish` is its first rule; the `replaced` variable is `State::replaced_voters`, shown by `bi status`. |
| `Crash(m)` | the environment |

`Grow` leaves out the code's requirement that every voter acknowledged
recently, and `Place` leaves out the least-loaded policy; both only remove
behaviours. A voter that is marked down and has no replacement stays a voter.
The move leaves out the target's `Prepare` call, the source's time limits and
the passing of requests between machines. The code's admission also checks
that the machine is in contact with the mainframe, its serving lease, which the
model leaves to `SelfStop`. `CompleteMove` reads whether the target holds the
copy, which stands for the target's acknowledgement to the source.

## Models

Run times are on a 14-core laptop with the pinned tools, from `specs/check`
run by `cargo xtask check` on 2026-12-18, on a machine busy with other work
(load average about 16). All ten together took about 6 min 23 s; the two drain
models about 55 s of it. Adding draining left every older model's states as
they were, and so did the majority guards and the drain-voters model, added
later the same day: all eleven then took about 10 min in a `cargo xtask check`
that shared the machine with other builds, the three drain models about 66 s
of it, the moves model 4 min 30 s and the safety model 2 min 41 s. `MCPlacement.moves.cfg` and
`MCPlacement.safety.cfg` are most of it. Only `MCPlacement.moves-apps.cfg` and
`MCPlacement.admission.cfg` set `ServeByView`; none but the moves model
restarts a unit.

| Configuration | Instance | Symmetry | Distinct states | Time |
| --- | --- | --- | --- | --- |
| `MCPlacement.safety.cfg` | 4 machines, 3 voters, 2 apps, 2 crashes, 1 suspicion; no moves, counts 0 | apps, voters, non-voters | 4,085,985 (53,134,472 generated) | 1 min 50 s |
| `MCPlacement.growth.cfg` | 3 machines, 1 voter, 1 app, 2 crashes, 1 suspicion; no moves, counts 0 | apps, voters, non-voters | 6,979 (44,701 generated) | under 1 s |
| `MCPlacement.moves.cfg` | 3 machines, all voters, 1 app, 2 moves, counts to 1, 1 restart, 1 suspicion, 1 deploy again, no crash | apps, voters | 12,554,335 (128,879,665 generated) | 2 min 36 s |
| `MCPlacement.moves-apps.cfg` | 2 machines, 1 voter, 2 apps, 2 moves, counts to 1, 1 suspicion, `ServeByView`; no crash, deploy again or restart | apps | 1,738,304 (14,094,620 generated) | 16 s |
| `MCPlacement.admission.cfg` | 1 machine, the voter, 1 app, 1 deploy again, counts to 1, `ServeByView`; no moves, suspicion, crash or restart | none | 15 (21 generated) | under 1 s |
| `MCPlacement.counts.cfg` | 2 machines, 1 voter, 1 app, 2 moves, counts to 2; no suspicion, crash, deploy again or restart | none | 5,214 (19,010 generated) | under 1 s |
| `MCPlacement.liveness.cfg` | 4 machines, 3 voters, 1 app, 1 crash, 1 suspicion; no moves, counts 0 | none | 102,146 (812,161 generated) | 16 s |
| `MCPlacement.moves-liveness.cfg` | 3 machines, all voters, 1 app, 1 move, counts 0, 1 crash, 1 suspicion | none | 124,139 (988,697 generated) | 20 s |
| `MCPlacement.drain.cfg` | 2 machines, 1 voter, 2 apps, 2 moves, counts to 1, 1 drain (of the non-voter), 1 suspicion, `ServeByView`; no crash, deploy again or restart | apps | 3,523,138 (29,091,395 generated), depth 36 | 57 s |
| `MCPlacement.drain-liveness.cfg` | 3 machines, all voters, 1 app, 1 move, counts 0, 1 drain, 1 crash; no suspicion | none | 40,424 (224,291 generated) | 9 s |
| `MCPlacement.drain-voters.cfg` | 4 machines, 3 voters, no app, 2 drains, 2 crashes, 1 suspicion | voters, non-voters | 1,810 (4,294 generated), depth 13 | under 1 s |

`Freeze` requiring a unit that is not frozen left every model's distinct
states as they were and removed only steps: a unit frozen for a later move
after a resume is the same state as one relabelled without it.

The bounds are constants of the specification, each with an `ASSUME`, guarding
the actions they count: `MaxCrashes` (`Crash`), `MaxSuspicions` (`Suspect`),
`MaxRedeploys` (deploying a placed app again), `MaxMoves` (`BeginMove`; also
the largest move id), `MaxCount` (`Serve` stops at it), `MaxRestarts`
(`Restart`; also the largest restart number in a lineage) and `MaxDrains`
(`Drain`; machines drained in all). `ServeByView` is not
a bound: it chooses between the permissive `Serve` and the code's admission.
Incarnations, lineages and the log need no bound of their own: each value comes
from a bounded step, from `Place` after a machine is marked down, or from the
first `Place` of an app.

The safety model exercises `Replace`; with one non-voter `Grow` is never
enabled there. The growth model exercises `Grow` from one voter to three. The
moves model has no crash because a crash on top of everything else takes the
run well past fifteen minutes (before restarts were modelled, counts to 1 and
one crash were 19,505,050 states in under 6 minutes); a false alarm already
ends moves and leaves a machine answering from a replaced incarnation, and the
moves-liveness model has a crash. The moves model counts to 1, not 2: the
stronger `Continuity` and the restart took counts to 2 to 30,885,438 states and
7 min 55 s, which passes but leaves too little of the twelve minutes `check` may
take. One answer is all a wrong rule needs to lose (every mutation of
`Continuity` below is caught at counts to 1), but a loss from one positive
count to another needs counts to 2; the counts model has that, narrowed to what
it takes. The moves-liveness model's counts
stay at 0 because `Serve` is not a duty and `Serving` needs no answer; two
moves there take over ten minutes.

The moves-apps model is the smallest that challenges the global guard on
`BeginMove`: two machines and two apps, so one app can be moving while the
other is placed with somewhere to go. One voter and a non-voter, because the
voters must be odd. It counts to 1 and has a false alarm only so that a machine
can see itself replaced while its unit could still answer, which is what
`ServeByView` must refuse; a move of each app is wanted at once with counts at
0 and no false alarm. It has no crash, deploy again or restart; the moves model
has those.

The admission model is the smallest in which the incarnation half of the
code's admission decides: one machine, the one voter, and one app deployed
again on it once. Its view can place the app on it under the new incarnation
while its unit still runs the old one (mutation 16). In the moves-apps model a
machine's view never places an app on it under another incarnation than its
unit's, so that half is never tested there.

The counts model checks `Continuity` past one answer: a client can be
answered 1 before the first move and 2 before the second, so a stale copy is a
loss between two positive counts (mutation 17). Two machines, one of them the
voter, one app, two moves and nothing else: no false alarm, crash, deploy
again or restart, and the permissive `Serve`. The stale copy it can show is
the copy of an aborted first move: the copy of a completed first move is
addressed to the second move's source, whatever the number of machines, and
reaching a target that held it would take a third move. It is small (5,214
states); the moves model covers the rest at counts to 1.

Draining has models of its own, and every other model sets `MaxDrains` to 0,
which leaves its states as they were: `draining` and `finished` stay empty. The
drain model is the moves-apps instance with one drain and one false alarm: two
machines, one of them the voter, two apps moved up to twice in all, counts to
1 and `ServeByView`. Two apps, so that a drain can have one unit moved off and
one still to move, and a move towards the machine and a move away from it can
both be met; counts to 1, so that `Continuity` holds a unit that moves off a
draining machine to its answered count; the false alarm, so that a draining
machine can be marked down before its drain finishes. Only the non-voter can
drain: draining the only voter is refused. Before that guard the model drained
either machine, with 5,307,972 states. The drain-liveness model is the
moves-liveness instance with one drain and no false alarm: with one it reached
606,437 states and took 2 min 16 s, too much of the twelve minutes, and the
drain model already has one.

The drain-voters model checks the majority rule: four machines, three of them
voters, no app, two drains, two crashes and one false alarm. A voter can
drain, finish, stop and be replaced by the spare, and then a second voter can
drain; a voter and the spare can drain at once; a voter can be down and not
yet replaced while another drains. It has no app because draining a machine
with units is the drain model's: one app moved once here, with one crash,
took 9,456,226 states and 3 min 46 s.

### Reachable states

Each was confirmed by checking, on a scratch copy, a property that claims the
state never happens and seeing TLC violate it, with one worker so that the
behaviour is a shortest one, except where the row says otherwise. Lengths count
states, including the initial one. The rows on the safety and growth instances
were recorded before moves were added; the rest on the current model, and were
checked again after `Freeze` was made to require a unit that is not frozen
(2026-12-13), with the same lengths.

| State | Model | Counterexample |
| --- | --- | --- |
| Two machines run the same app | safety instance | 9 states: deploy, place on m1, m1 observes, aligns, `Suspect(m1)`, place on m2, m2 observes, aligns |
| A crash has happened, the mainframe is `Healthy`, and an app is `Serving` | safety instance | 6 states |
| A `Replace` has been finished | safety instance | 5 states: crash m1, detect, `Replace(m1, m4)`, `Finish` |
| A machine crashed while a change of voters was half done | safety instance | 5 states: crash, detect, crash, `Replace` |
| A `Grow` has been finished | growth instance | 3 states: `Grow`, `Finish` |
| Two live machines can answer for the same app at once | moves instance | 9 states: as the first row; the old machine answers under the replaced incarnation |
| A source resumes and answers, from the state it copied, after its move was aborted, although it had sent a copy | moves instance | 12 states: begin, abort; the source's view skips from no placement to the move in progress, so it starts, freezes and sends; it then sees the abort, resumes and answers |
| A unit restarts after its move began, answers from its new lineage, and that count is carried by the move | moves instance | 15 states: begin, the source starts, `Restart`, answers 1, freezes, sends, the target accepts, `CompleteMove`, the target adopts at 1. The answer came after `BeginMove`, so a floor taken there would have been 0 |
| A count answered before the first of two moves is still the floor after the second | moves instance | 22 states, with all workers (one worker had not reached it after ten minutes): m1 answers 1, move 1 to m2 completes, move 2 back to m1 begins before m2 has adopted; m2 adopts, freezes and sends, move 2 completes, and m1 adopts at 1 under incarnation 3 with `answered` still 1 |
| A move of each app is wanted at once: one is moving, and `BeginMove` of the other is enabled but for the global guard | moves-apps instance | 6 states: deploy both, place both, begin a move of one |
| A live machine runs a unit that could still answer, but its own view no longer admits it | moves-apps instance | 7 states: deploy, place on m1, m1 observes and starts, `Suspect(m1)`, m1 observes |
| A machine's view places the app on it under an incarnation other than its unit's: the app was deployed again there, and the machine has seen it but not yet replaced its unit | admission instance | 7 states: deploy, place on m1, deploy again, m1 observes the first placement and starts, m1 observes the second |
| A source whose unit was frozen for a move that was aborted freezes it for the next move, after a resume | moves instance | 13 states: begin, abort, begin; the source's view lands on the first move, it starts, freezes and sends; it sees the second move, resumes, and freezes for it |
| A client answered 1 before the first move's copy and 2 before the second's, and the second move's target runs at 2 | counts instance | 21 states: the first move is aborted after the source froze at 1 and sent; it resumes, answers 2, freezes for the second move and sends; the target adopts at 2. With both moves completed (incarnation 3): 23 states, m1 answers 1, the first move completes, m2 adopts and answers 2, the second move back to m1 completes, and m1 adopts at 2 |
| A unit answered on a draining machine moves off it, the drain finishes, and the target runs the unit at the count answered | drain instance | 16 states: deploy, place, `Drain` of the app's machine, begin the move to the other, the source observes, starts its unit and answers 1, freezes, sends, the target observes and accepts, `CompleteMove`, the target observes and adopts at 1, `FinishDrain` of the source. Recorded on 2026-12-18 with the drain's first move id added to a scratch copy, so that the claim could require the move to be one the drain began; without it TLC first reports a move that completed before the drain began. Not run again since the majority guard left only the non-voter able to drain |
| A voter drains, is replaced, and then a second voter drains | drain-voters instance | 7 states: m1 crashes, `Drain(m1)`, `Detect(m1)`, `Replace(m1, m4)`, `Finish`, `Drain(m2)`. Recorded on 2026-12-18 |
| Two machines drain at once, neither finished | drain-voters instance | 3 states: `Drain(m1)`, a voter, then `Drain(m4)`, the spare. Recorded on 2026-12-18 |

`Freeze` relabelling a frozen unit is no longer possible. A property of steps
saying that a unit becomes frozen only from not frozen
(`unit'[m][a].frozenFor # NoMove /\ unit'[m][a].frozenFor # unit[m][a].frozenFor => unit[m][a].frozenFor = NoMove`),
checked on a scratch copy over the whole moves instance with all workers,
reports no error (12,554,335 distinct states, 3 min 9 s). The same property
against the old guard (`u.frozenFor # v.moving[a].id`) fails in 11 states: the
source freezes for the first move, which was aborted, observes the second, and
freezes for it with no resume between.

### Mutations

Each error was introduced on its own in a scratch copy under
`target/spec-mutations/` and checked with
`java -cp ~/.cache/big-iron/tla-tools/v1.7.4/tla2tools.jar tlc2.TLC`. Rows 1
to 6 were recorded on the model before views and moves were added; rows 7 to
15 on the current model, with lineages and restarts. They use one worker, so a
safety counterexample is a shortest one; a liveness counterexample need not
be. Rows 9 and 11 were checked against the one property they break, as TLC
does not name the property when several temporal ones are listed; row 17 as
its row says. Rows 16 and 17 were recorded on the current model.

| Mutation | Model | Caught by | Counterexample |
| --- | --- | --- | --- |
| 1. `Place` allowed on a machine marked down | safety | `PlacedOnEligible` | 6 states |
| 2. `MarkDown` does not clear placements | safety | `PlacedOnEligible` | 4 states |
| 3. `Replace` allowed while `d` is alive | safety | `ReplaceNeverStrands` | 5 states: crash m1, `Suspect(m2)`, crash m4, `Replace(m2, m4)`; the old voters still have a majority alive (m2, m3), the new ones do not (m3 only) |
| 4. A `Shrink(d)` action that drops a down voter with no replacement | safety | `VotersOdd` | 3 states: `Suspect(m1)`, `Shrink(m1)` |
| 5. No fairness on `Detect` | liveness | `AppsServed` | 8 states, then stuttering: the app's machine crashes and is never marked down |
| 6. No fairness on `Finish` | liveness | `ChangesFinish` | 9 states, then stuttering: a `Replace` is never finished |
| 7. The target unfreezes a copy as soon as it arrives (`Accept` also makes it the running unit) | moves | `NoFork` | 13 states: begin, abort; the source's view skips to the move in progress, it starts, freezes and sends; it sees the abort and resumes; the target, still seeing the move, accepts and runs the copy unfrozen under the same incarnation and lineage |
| 8. The target starts fresh instead of adopting | moves | `Continuity` | 13 states: begin, the source starts, freezes and sends, the target accepts, `CompleteMove`, the target starts at 0 under a new lineage. No answer is needed: the target does not run the lineage the placement continues |
| 9. The target never adopts; the copy stays held | moves-liveness | `AppsServed` | 15 states, then stuttering: the source freezes and sends and then crashes, `CompleteMove` places the app on the target, which holds the copy and runs nothing |
| 10. The target accepts a copy without checking that its view shows that move in progress | moves | `Continuity` | 13 states: the target accepts before its view shows the move, `CompleteMove` follows, the target's local rule, still seeing the move not begun, drops the copy, then sees the completed move and starts fresh. A late copy of an earlier attempt replacing a later one is another way to fail; TLC reports this shorter one |
| 11. No fairness on `AbortMove` | moves-liveness | `MovesFinish` | 12 states, then stuttering: a move is begun, the source freezes and sends, the target accepts, and the move is never completed or aborted |
| 12. The source's copy is taken before its last answer: a frozen unit still answers (finding 6 of the slice 1 review; the same as sending the count from `BeginMove`) | moves | `Continuity` | 14 states: begin, the source starts, freezes at 0 and sends 0, answers 1, the target accepts, `CompleteMove`, the target adopts at 0 below `answered` 1. The same mutation on the model before this change, with the floor taken at `BeginMove`, is not caught: every state passes (see below) |
| 13. A restart loses the state but keeps the lineage, so the loss is not declared | moves | `Continuity` | 7 states: deploy, place, the unit starts, answers 1, restarts at 0 |
| 14. `Serve` does not look at the machine's view (finding 7) | moves-apps | `AnswersByView` | 8 states: deploy, place on m1, m1 starts, `Suspect(m1)`, m1 observes that it is marked down, m1 answers |
| 15. `BeginMove` guards one move per app instead of one in the whole mainframe (finding 8) | moves-apps | `OneMoveAtATime` | 7 states: deploy both, place both, begin a move of each |
| 16. `Serve`'s guard drops the incarnation: `Admitted` asks only that the view place the app here, while `AnswersByView` keeps its own statement of the rule (finding 11 of the repairs review) | admission | `AnswersByView` | 8 states: deploy, place on m1, deploy again, m1 observes the first placement and starts its unit, observes the deploy again, and answers from the old unit before replacing it. The moves-apps model does not catch it: no error over its 1,738,304 states |
| 17. The target holds any copy addressed to it as the copy of the move its view shows in progress, so the second move's target adopts the copy taken for the first (finding 13) | counts | `NoFork`, then `Continuity` | `NoFork` first, 17 states at counts 0: the source never froze for the second move. Checked for `NoFork => Continuity` with every copy taken at a positive count (a scratch `CONSTRAINT`): 20 states, a rollback from 2 to 1: the source's view lands on the aborted first move, it answers 1, freezes and sends 1; it sees the second move, resumes, answers 2 and freezes for it; the target accepts the copy of the first move as the second's, `CompleteMove`, and the target adopts at 1 below `answered` 2. `Continuity` alone, unconstrained: 18 states, a rollback from 1 to 0 |

Rows 18 to 22 were recorded on 2026-12-18 on the drain model, with the
draining rules of this change, each in its own scratch copy under
`target/spec-mutations-drain/`. A row that reports no error was run with all
workers, as no counterexample was expected.

| Mutation | Model | Caught by | Counterexample |
| --- | --- | --- | --- |
| 18. `FinishDrain` without the check for a move towards the machine | drain | nothing: no error, 5,307,972 distinct states, as many as the model without the mutation | None. `Drain` ends a move towards the machine and `BeginMove` refuses a new one, so no reachable record has a move towards a draining machine and the check never decides. An arriving unit cannot be lost this way: a move towards the machine that completed has placed the unit there, which the check that nothing is placed refuses (row 20), and one still in progress is ended by `MarkDown` and the source resumes (row 22). The code keeps the check at apply time all the same |
| 19. `BeginMove` towards a draining machine allowed | drain | `OneMoveAtATime` | 5 states: deploy, place on one machine, `Drain` of the other, begin a move towards it |
| 20. `FinishDrain` without the check that nothing is placed on the machine | drain | `FinishDrainLeavesNothing` | 5 states: deploy, place, `Drain` of the app's machine, `FinishDrain` of it with the unit still there: its state is lost and the app is placed afresh elsewhere. No other property catches it: with `FinishDrainLeavesNothing` left out, no error over 12,041,218 distinct states (2 min 15 s) |
| 21. `FinishDrain` decides from the machine's own view that it is empty (the proposer's view instead of the record) | drain | `FinishDrainLeavesNothing` | 5 states: deploy, place, `Drain` of the app's machine, `FinishDrain` of it while its view is still the first record, with nothing placed |
| 22. `Drain` keeps a move towards the machine, and `FinishDrain` does not check for one (row 18 with the move left to arrive) | drain | `OneMoveAtATime`, then `FinishDrainLeavesNothing` | `OneMoveAtATime` first, 5 states: deploy, place, begin a move, `Drain` of its target. Without it, `FinishDrainLeavesNothing` in 6: then `FinishDrain` of the target while the move goes to it. Without both, no error over 5,397,870 distinct states: `MarkDown` ends the move and the source resumes its unit, so nothing is lost |

Rows 23 to 25 were recorded on 2026-12-18 on the drain-voters model, each in
its own scratch copy under `target/spec-mutations-voters/`, with one worker.

| Mutation | Model | Caught by | Counterexample |
| --- | --- | --- | --- |
| 23. `Drain` without its majority guard | drain-voters | `DrainsLeaveAMajority` | 3 states: `Drain(m1)`, `Drain(m2)`; only m3 of the three voters is not leaving |
| 24. `FinishDrain` without its majority guard | drain-voters | `FinishDrainKeepsAMajority` | 4 states: `Drain(m1)`, `Suspect(m2)`, `FinishDrain(m1)`; only m3 of the three voters is not down. With `FinishDrainKeepsAMajority` left out, no error over the model's 1,810 distinct states (all workers): `DrainsLeaveAMajority` does not see it |
| 25. `Replace` takes a draining spare | drain-voters | `DrainsLeaveAMajority` | 6 states: m1 crashes, `Drain(m2)`, `Detect(m1)`, `Drain(m4)`, `Replace(m1, m4)`; of the new voters m2, m3 and m4, only m3 never drained |

Rows 7 to 15 were run again after `Freeze` was made to require a unit that is
not frozen and `AnswersByView` was given its own statement of the rule
(2026-12-13); each fails as recorded, with the same length. The stale copy of
mutation 17 is one taken for an aborted first move: the copy of a completed
first move is addressed to the machine the second move leaves.

Mutation 12 was also run on the model as it was before this change (floor at
`BeginMove`, `answered` reset by `CompleteMove`), with its moves configuration
of counts to 2: TLC reported no error after 81,811,004 distinct states
(23 min 21 s). The old `Continuity` let a moved unit lose an acknowledged count.

## Layout

```text
specs/
├── check                           # runs every model
├── Placement.tla                   # the specification
├── MCPlacement.tla                 # model-checking wrapper
├── MCPlacement.safety.cfg          # invariants, 3 voters and a spare, with symmetry
├── MCPlacement.growth.cfg          # invariants, 1 voter growing to 3, with symmetry
├── MCPlacement.moves.cfg           # invariants of moves, 3 voters, with symmetry
├── MCPlacement.moves-apps.cfg      # moves of two apps and the code's admission, with symmetry
├── MCPlacement.admission.cfg       # the code's admission across a deploy again, one machine
├── MCPlacement.counts.cfg          # two moves counting to 2, two machines
├── MCPlacement.drain.cfg           # invariants of draining, two machines and two apps
├── MCPlacement.drain-voters.cfg    # draining keeps the voters a majority, 3 voters and a spare
├── MCPlacement.liveness.cfg        # temporal properties, 3 voters and a spare
├── MCPlacement.moves-liveness.cfg  # temporal properties with a move, 3 voters
└── MCPlacement.drain-liveness.cfg  # temporal properties with a drain, 3 voters
```

## Conventions

- **One wrapper per specification.** `MC<Name>.tla` extends `<Name>.tla` and
  holds anything that exists only to shrink a TLC run, such as symmetry sets.
  The specification stays readable on its own.
- **Configurations are named `MC<Name>.<purpose>.cfg`.** `check` pairs each one
  with the module named before the first dot.
- **Safety and liveness are separate models.** TLC's symmetry reduction is
  unsound for temporal properties, so the safety model uses symmetry on a larger
  instance and the liveness model does not.
- **Every constant has an `ASSUME`** that states which values are valid.
- **Models in CI finish in minutes.** Each configuration stays under about
  fifteen minutes on a laptop; state spaces grow fast with each node, count
  and bound. Keep larger instances for local runs.
- **Deadlock checking stays on.** A model that stops is treated as a failure
  unless the specification says stopping is correct.
- **Show that a new property can fail.** Break the specification on purpose and
  confirm TLC reports a violation, and confirm the interesting states are
  reachable. A property that cannot fail checks nothing.
- **State what is assumed and left out** in the module's header comment.

## Updating the tools

`check` pins the TLA+ tools release and its SHA-256. To upgrade, change
`TLA_TOOLS_VERSION` and `TLA_TOOLS_SHA256` together. Pin a stable release
only: the jar of a pre-release is rebuilt in place, so its checksum stops
matching. Renovate does not track this pin.
