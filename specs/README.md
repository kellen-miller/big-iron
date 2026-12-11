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
  -config MCPageCoherence.safety.cfg MCPageCoherence.tla
```

When a check fails, TLC prints the shortest behaviour that breaks the property.

## What is specified

| Specification | Protocol | Checked |
| --- | --- | --- |
| `PageCoherence.tla` | Read and write access to one guest page, coordinated by the page's home node | No stale reads, one writer at a time, an accurate directory, and every request eventually granted |
| `Placement.tla` | Placing app units on machines, restarting them after a machine fails, and changing the voters | Units placed only on machines not marked down, nothing running on a dead machine, down is forever, odd voters, replacing a voter never strands the mainframe, growing strands it only if both new voters die; while the mainframe stays healthy every deployed app is served again and a change of voters finishes |

`PageCoherence` assumes that messages arrive exactly once in any order, that
nodes do not fail, and that a node never drops a copy on its own. Node failure,
eviction, and vCPU migration are not specified yet.

`Placement` does not model consensus, networking or time. The replicated state
is one record that changes atomically, and only while a majority of the voters
is alive (`CanCommit`), and of the replaced voters too while a change of voters
is half done. Machines never come back, and joining is not modelled. Two
machines may run the same unit for a while, after a live machine is wrongly
marked down and before it stops itself; units are stateless, so that is allowed
and is not a safety property. The model stops once its bounds are used up and
every duty is done, which is correct, so its configurations turn deadlock
checking off.

## Placement and the code

The specification was written before the code; the code follows it.

| Action | Implementation |
| --- | --- |
| `Deploy(a)` | the `DeployApp` command |
| `Place(a, m)` | `big_iron_mainframe::placement::decide` and the `PlaceUnit` command. The code picks the least loaded machine; the specification allows any machine that is not marked down. |
| `Start(m, a)`, `Stop(m, a)` | each machine's loop that keeps its units in line with the replicated state |
| `Detect(m)`, `Suspect(m)` | `big_iron_mainframe::failure::suspects` and the `MarkMachineDown` command. `Suspect` is a live machine that was silent longer than the grace period. |
| `SelfStop(m)` | the machine's serving lease, shorter than the grace period, and its reaction to seeing itself marked down |
| `Replace(d, s)`, `Grow(s1, s2)`, `Finish` | `big_iron_mainframe::membership::next_change`. `Finish` is its first rule; the `replaced` variable is `State::replaced_voters`. |
| `Crash(m)` | the environment |

`Grow` leaves out the code's requirement that every voter acknowledged
recently, and `Place` leaves out the least-loaded policy; both only remove
behaviours. A voter that is marked down and has no replacement stays a voter.

## Models

Run times are on a 14-core laptop with the pinned tools.

| Configuration | Instance | Symmetry | Distinct states | Time |
| --- | --- | --- | --- | --- |
| `MCPageCoherence.safety.cfg` | 4 nodes, 2 writes | non-home nodes | 37,674 | under 1 s |
| `MCPageCoherence.liveness.cfg` | 3 nodes, 1 write | none | 4,552 | under 1 s |
| `MCPlacement.safety.cfg` | 4 machines, 3 voters, 2 apps, 2 crashes, 1 suspicion | apps, voters, non-voters | 2,832 (12,603 generated) | under 1 s |
| `MCPlacement.growth.cfg` | 3 machines, 1 voter, 1 app, 2 crashes, 1 suspicion | apps, voters, non-voters | 645 (1,873 generated) | under 1 s |
| `MCPlacement.liveness.cfg` | 4 machines, 3 voters, 1 app, 1 crash, 1 suspicion | none | 1,186 (3,322 generated) | under 1 s |

The safety model exercises `Replace`; with one non-voter `Grow` is never
enabled there. The growth model exercises `Grow` from one voter to three.

### Reachable states

Each was confirmed by checking, on a scratch copy, a property that claims the
state never happens and seeing TLC violate it. Lengths count states, including
the initial one.

| State | Model | Counterexample |
| --- | --- | --- |
| Two machines run the same unit | safety instance | 7 states: deploy, place on m1, start, `Suspect(m1)`, place on m2, start on m2 |
| A crash has happened, the mainframe is `Healthy`, and an app is `Serving` | safety instance | 5 states |
| A `Replace` has been finished | safety instance | 5 states: crash m1, detect, `Replace(m1, m4)`, `Finish` |
| A machine crashed while a change of voters was half done | safety instance | 5 states: crash m1, detect, `Replace(m1, m4)`, crash m2 |
| A `Grow` has been finished | growth instance | 4 states: deploy, `Grow`, `Finish` |

### Mutations

Each error was introduced on its own in a scratch copy under
`target/spec-mutations/` and checked with
`java -cp ~/.cache/big-iron/tla-tools/v1.8.0/tla2tools.jar tlc2.TLC`.

| Mutation | Model | Caught by | Counterexample |
| --- | --- | --- | --- |
| 1. `Place` allowed on a machine marked down | safety | `PlacedOnEligible` | 6 states |
| 2. `MarkDown` does not clear placements | safety | `PlacedOnEligible` | 4 states |
| 3. `Replace` allowed while `d` is alive | safety | `ReplaceNeverStrands` | 5 states: crash m1, `Suspect(m2)`, crash m4, `Replace(m2, m4)`; the old voters still have a majority alive (m2, m3), the new ones do not (m3 only) |
| 4. A `Shrink(d)` action that drops a down voter with no replacement | safety | `VotersOdd` | 3 states: `Suspect(m1)`, `Shrink(m1)` |
| 5. No fairness on `Detect` | liveness | `AppsServed` | 8 states, then stuttering: the app's machine crashes and is never marked down |
| 6. No fairness on `Finish` | liveness | `ChangesFinish` | 9 states, then stuttering: a `Replace` is never finished |

## Layout

```text
specs/
├── check                           # runs every model
├── PageCoherence.tla               # the specification
├── MCPageCoherence.tla             # model-checking wrapper
├── MCPageCoherence.safety.cfg      # invariants, 4 nodes, with symmetry
├── MCPageCoherence.liveness.cfg    # temporal properties, 3 nodes
├── Placement.tla                   # the specification
├── MCPlacement.tla                 # model-checking wrapper
├── MCPlacement.safety.cfg          # invariants, 3 voters and a spare, with symmetry
├── MCPlacement.growth.cfg          # invariants, 1 voter growing to 3, with symmetry
└── MCPlacement.liveness.cfg        # temporal properties, 3 voters and a spare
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
- **Models in CI finish in seconds.** State spaces grow fast with each node.
  Keep larger instances for local runs.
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
