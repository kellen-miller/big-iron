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
| `Placement.tla` | Placing app units on machines, restarting them after a machine fails, moving a unit with its state, and changing the voters | Units placed only on machines not marked down, one move at a time, nothing running on a dead machine, down is forever, odd voters, replacing a voter never strands the mainframe, growing strands it only if both new voters die, no two machines answer from the same state (`NoFork`), a moved unit keeps its state (`Continuity`); while the mainframe stays healthy every deployed app is served again, a change of voters finishes and a move finishes |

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
`[moveId, count, lineage]` received for a move. `lineage` is the incarnation the
unit was started fresh under: a move copies it, a fresh start renews it.

`Align(m, a)` is the local rule, read from the view and the machine's own units
only. Placed here: keep a running unit of the placement's incarnation, and
resume it if it is frozen for a move that is not in progress; else adopt a held
copy whose move is the placement's `carried`; else drop both and start fresh.
Not placed here: drop the running unit, and keep a held copy only while its move
is in progress towards this machine. `Serve(m, a)` lets a running unit that is
not frozen answer and increase its count.

A move: `BeginMove(a, m)` (the app is placed elsewhere, `m` is not marked down,
no move in progress anywhere); the source, seeing it, freezes its unit
(`Freeze`) and sends a copy (`Send`), which stays in flight and may arrive late
or twice; the target holds a copy only if its view shows that move in progress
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
that descend from the same fresh start.

### Properties of moves

- `NoFork`: never two machines with a running, unfrozen unit of the same app
  with the same incarnation, or with the same lineage.
- `Continuity`: a running, unfrozen unit of the current incarnation, when the
  placement was set by a completed move, has a count at least `floor[id]`: the
  highest count answered under the moved incarnation when the move was begun.
  `answered[a]` is that history: the highest count answered under the app's
  current incarnation. Answers from a machine still serving an incarnation the
  record has replaced (one wrongly marked down) are not counted. Deploying again
  or marking the target down changes the placement, after which the property no
  longer applies. A fresh start after a completed move breaks it.
- `MovesFinish`: while the mainframe stays healthy, a move in progress is
  eventually completed or aborted. It rests on weak fairness of `AbortMove`,
  the leader's time limit.
- `Serving(a)`: some live machine runs a unit of the app's current incarnation
  that is not frozen. `AppsServed` uses it.

## Placement and the code

The specification was written before the code; the code follows it.

| Action | Implementation |
| --- | --- |
| `Deploy(a)` | the `DeployApp` command; deploying a placed app again gives it a new incarnation |
| `Place(a, m)` | `big_iron_mainframe::placement::decide` and the `PlaceUnit` command. The code picks the least loaded machine; the specification allows any machine that is not marked down. |
| `Observe(m)` | the machine's stream of the replicated state |
| `Align(m, a)` | each machine's loop that keeps its units in line with the replicated state; for moves, the planned pure local rule in `crates/machine/src/local.rs` |
| `Serve(m, a)` | a request answered by the unit |
| `BeginMove`, `CompleteMove`, `AbortMove` | the planned `BeginMove`, `CompleteMove` and `AbortMove` commands; `AbortMove` also stands for the leader's time limit |
| `Freeze(m, a)`, `Send(m, a)`, `Accept(m, c)` | the planned `crates/machine/src/moves.rs`: capture on the source, and `UnitService.Receive` on the target |
| `Detect(m)`, `Suspect(m)` | `big_iron_mainframe::failure::suspects` and the `MarkMachineDown` command. `Suspect` is a live machine that was silent longer than the grace period. |
| `SelfStop(m)` | the machine's serving lease, shorter than the grace period, and its reaction to seeing itself marked down |
| `Replace(d, s)`, `Grow(s1, s2)`, `Finish` | `big_iron_mainframe::membership::next_change`. `Finish` is its first rule; the `replaced` variable is `State::replaced_voters`. |
| `Crash(m)` | the environment |

`Grow` leaves out the code's requirement that every voter acknowledged
recently, and `Place` leaves out the least-loaded policy; both only remove
behaviours. A voter that is marked down and has no replacement stays a voter.
The move leaves out the target's `Prepare` call, the source's time limits and
the routing of requests by incarnation; `Serve` lets any running unit that is
not frozen answer, whatever its view says, which only adds behaviours.
`CompleteMove` reads whether the target holds the copy, which stands for the
target's acknowledgement to the source.

## Models

Run times are on a 14-core laptop with the pinned tools. All five together
take about nine minutes; `MCPlacement.moves.cfg` is most of it.

| Configuration | Instance | Symmetry | Distinct states | Time |
| --- | --- | --- | --- | --- |
| `MCPlacement.safety.cfg` | 4 machines, 3 voters, 2 apps, 2 crashes, 1 suspicion; no moves, counts 0 | apps, voters, non-voters | 4,085,985 (53,134,472 generated) | 1 min 40 s |
| `MCPlacement.growth.cfg` | 3 machines, 1 voter, 1 app, 2 crashes, 1 suspicion; no moves, counts 0 | apps, voters, non-voters | 6,979 (44,701 generated) | under 1 s |
| `MCPlacement.moves.cfg` | 3 machines, all voters, 1 app, 2 moves, counts to 2, 1 suspicion, 1 deploy again, no crash | apps, voters | 23,184,074 (234,254,926 generated) | 5 min 46 s |
| `MCPlacement.liveness.cfg` | 4 machines, 3 voters, 1 app, 1 crash, 1 suspicion; no moves, counts 0 | none | 102,146 (812,161 generated) | 28 s |
| `MCPlacement.moves-liveness.cfg` | 3 machines, all voters, 1 app, 1 move, counts 0, 1 crash, 1 suspicion | none | 124,109 (988,637 generated) | 34 s |

The bounds are constants of the specification, each with an `ASSUME`, guarding
the actions they count: `MaxCrashes` (`Crash`), `MaxSuspicions` (`Suspect`),
`MaxRedeploys` (deploying a placed app again), `MaxMoves` (`BeginMove`; also
the largest move id) and `MaxCount` (`Serve` stops at it). Incarnations and the
log need no bound of their own: each value comes from a bounded step, from
`Place` after a machine is marked down, or from the first `Place` of an app.

The safety model exercises `Replace`; with one non-voter `Grow` is never
enabled there. The growth model exercises `Grow` from one voter to three. The
moves model has no crash because a crash on top of everything else takes the
run well past fifteen minutes (with counts to 1 instead of 2 and one crash it
is 19,505,050 states in under 6 minutes); a false alarm already ends moves and
leaves a machine answering from a replaced incarnation, and the
moves-liveness model has a crash. Its counts stay at 0 because `Serve` is not
a duty and `Serving` needs no answer; two moves there take over ten minutes.

### Reachable states

Each was confirmed by checking, on a scratch copy, a property that claims the
state never happens and seeing TLC violate it, with one worker so that the
behaviour is a shortest one. Lengths count states, including the initial one.

| State | Model | Counterexample |
| --- | --- | --- |
| Two machines run the same app | safety instance | 9 states: deploy, place on m1, m1 observes, aligns, `Suspect(m1)`, place on m2, m2 observes, aligns |
| A crash has happened, the mainframe is `Healthy`, and an app is `Serving` | safety instance | 6 states |
| A `Replace` has been finished | safety instance | 5 states: crash m1, detect, `Replace(m1, m4)`, `Finish` |
| A machine crashed while a change of voters was half done | safety instance | 5 states: crash, detect, crash, `Replace` |
| A `Grow` has been finished | growth instance | 3 states: `Grow`, `Finish` |
| Two machines can answer for the same app at once | moves instance | 9 states: as the first row; the old machine answers under the replaced incarnation |
| A moved unit answers from the state it carried, beyond the count at `BeginMove` | moves instance | 16 states: the source answers once, the move begins, the source answers again before it freezes, then freeze, send, accept, `CompleteMove`, the target adopts |
| A source resumes and answers after its move was aborted, although it had sent a copy | moves instance | 12 states: begin, abort; the source's view skips from no placement to the move in progress, so it starts, freezes and sends; it then sees the abort, resumes and answers |

### Mutations

Each error was introduced on its own in a scratch copy under
`target/spec-mutations/` and checked with
`java -cp ~/.cache/big-iron/tla-tools/v1.7.4/tla2tools.jar tlc2.TLC`. Rows 1
to 6 were recorded on the model before views and moves were added. Rows 7 to
11 use one worker, so a safety counterexample is a shortest one; a liveness
counterexample need not be.

| Mutation | Model | Caught by | Counterexample |
| --- | --- | --- | --- |
| 1. `Place` allowed on a machine marked down | safety | `PlacedOnEligible` | 6 states |
| 2. `MarkDown` does not clear placements | safety | `PlacedOnEligible` | 4 states |
| 3. `Replace` allowed while `d` is alive | safety | `ReplaceNeverStrands` | 5 states: crash m1, `Suspect(m2)`, crash m4, `Replace(m2, m4)`; the old voters still have a majority alive (m2, m3), the new ones do not (m3 only) |
| 4. A `Shrink(d)` action that drops a down voter with no replacement | safety | `VotersOdd` | 3 states: `Suspect(m1)`, `Shrink(m1)` |
| 5. No fairness on `Detect` | liveness | `AppsServed` | 8 states, then stuttering: the app's machine crashes and is never marked down |
| 6. No fairness on `Finish` | liveness | `ChangesFinish` | 9 states, then stuttering: a `Replace` is never finished |
| 7. The target unfreezes a copy as soon as it arrives (`Accept` also makes it the running unit) | moves | `NoFork` | 13 states: begin, abort; the source's view skips to the move in progress, it starts, freezes and sends; it sees the abort and resumes; the target, still seeing the move, accepts and runs the copy unfrozen under the same incarnation and lineage |
| 8. The target starts fresh instead of adopting | moves | `Continuity` | 15 states: the source answers 1, the move completes, the target starts at 0 |
| 9. The target never adopts; the copy stays held | moves-liveness | `AppsServed` | 15 states, then stuttering: after `CompleteMove` the target holds the copy and runs nothing |
| 10. The target accepts a copy without checking that its view shows that move in progress | moves | `Continuity` | 15 states: the target accepts before its view shows the move, `CompleteMove` follows, the target's local rule, still seeing the move not begun, drops the copy, then sees the completed move and starts fresh. A late copy of an earlier attempt replacing a later one is another way to fail; TLC reports this shorter one |
| 11. No fairness on `AbortMove` | moves-liveness | `MovesFinish` | 8 states, then stuttering: a move is begun and the source never freezes |

## Layout

```text
specs/
├── check                           # runs every model
├── Placement.tla                   # the specification
├── MCPlacement.tla                 # model-checking wrapper
├── MCPlacement.safety.cfg          # invariants, 3 voters and a spare, with symmetry
├── MCPlacement.growth.cfg          # invariants, 1 voter growing to 3, with symmetry
├── MCPlacement.moves.cfg           # invariants of moves, 3 voters, with symmetry
├── MCPlacement.liveness.cfg        # temporal properties, 3 voters and a spare
└── MCPlacement.moves-liveness.cfg  # temporal properties with a move, 3 voters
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
