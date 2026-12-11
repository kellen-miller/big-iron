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

`PageCoherence` assumes that messages arrive exactly once in any order, that
nodes do not fail, and that a node never drops a copy on its own. Node failure,
eviction, and vCPU migration are not specified yet.

## Layout

```text
specs/
├── check                           # runs every model
├── PageCoherence.tla               # the specification
├── MCPageCoherence.tla             # model-checking wrapper
├── MCPageCoherence.safety.cfg      # invariants, 4 nodes, with symmetry
└── MCPageCoherence.liveness.cfg    # temporal properties, 3 nodes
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
