# The wire

How Big Iron's programs talk to each other, and what to do to add a method.

## The rule

Every message the machines and `bi` send each other is a protobuf message defined in
`proto/bigiron/v1/`, carried as gRPC over the one mutual-TLS HTTP/2 port each machine listens
on. No JSON on the wire, and no text encoding of binary data inside a message. A bytes field
holds only content with its own format: a WebAssembly component, a certificate, a key.

Not covered by the rule:

- App traffic. An app's own HTTP, on its port and on the hop that carries a request to the
  machine running its unit (`/unit/<app>/...`), passes through unchanged.
- What `bi` prints. `bi mainframe status --json` is output for people and scripts, not a wire
  format.
- gRPC's own error framing: the `grpc-status` and `grpc-message` headers, and the
  base64-encoded status in the `grpc-status-details-bin` trailer.

## The services

Package `bigiron.v1`. Every method is unary.

| service | methods | who may call |
| --- | --- | --- |
| `ConsensusService` | `AppendEntries`, `Vote`, `PreVote`, `InstallSnapshot`, `Propose` | machines only |
| `JoinService` | `Join` | anyone |
| `OperatorService` | `GetStatus`, `Commission`, `Deploy`, `Decommission`, `Move` | operators only |
| `UnitService` | `Prepare`, `Receive` | machines only |

Who is calling comes from the client's certificate: a machine, an operator, or anonymous.
Ordinary outcomes are fields of the answer (`Join` answers joined or waiting, `Propose` answers
an outcome or not-leader, `Deploy` answers applied or rejected, `Move` answers an outcome and,
when applied, the id of the move). Errors are gRPC status codes: `InvalidArgument` for a
message that does not convert or a request that fails validation, `PermissionDenied`,
`NotFound`, `FailedPrecondition` (the machine's state does not show what the call needs, or the
machine cannot do what the call asks), `Unavailable` (try another machine or retry),
`ResourceExhausted` and `DeadlineExceeded`.

## Moving a unit

A move is carried out by machines; an operator only asks for it.

- `OperatorService.Move { app, machine }` resolves `machine` to the one machine that is up with
  that name (`NotFound` when there is none, `FailedPrecondition` when there are several),
  reads the next move id from the state of the machine it asked and proposes `BeginMove` with
  it. It answers applied only once that machine's own state shows a move begun under the id,
  waiting at most 5 s (`Unavailable` if it does not: the move may have begun). It names only a
  move it began itself. A stale id, which the rejection says, does not say whose move has it: a
  proposal made again after its answer was lost is refused the same way. The move under the id,
  in progress or ended, is this one if the state records it for this app, to this machine, with
  the start time the machine chose for its proposal; a record that differs is another's, and the
  machine tries the next id, at most five times in all. With no record of the id at all, as after
  the app was deployed or moved again, the machine cannot tell: it answers `Unavailable`, the
  move may have begun, and proposes nothing more. Start times are whole seconds, so two machines
  asked for the same move within one second are both answered with the one move that began. It
  answers applied with the move's id, or the rejection's reason.
- `bi` sends `Move` once, to one machine: the one that answered its `GetStatus`. A lost answer,
  `Unavailable` included, is not asked for again elsewhere; `bi app move` says the move may have
  begun. `Status.last_move_id` is the id of the last move begun in the state the status was read
  from, so a status says nothing about a move whose id is larger.
- The machine that has the unit sees the move in the replicated state and calls the target's
  `UnitService`. `Prepare { app, move_id }` makes the target compile the deployed component, so
  that a machine that cannot run it is found before anything is paused. `Receive { app,
  move_id, snapshot }` hands over the unit's state, which the target restores frozen and
  holds. Then the source proposes `CompleteMove`, or `AbortMove` with the reason.
- The limit of 20 s covers from the start of the capture to the target's acknowledgement of the
  snapshot, and nothing after it. A waiting request is also held up by what follows, which the
  limit does not bound: the mainframe committing the end of the move, then the target applying
  the commit and adopting the unit, or, after an abort, the source applying it and resuming its
  own. That is milliseconds on machines that keep up. With no leader nothing commits, and
  requests fail as they do for any app. The capture's own work cannot be cut short: a capture
  that leaves less than 5 s of the 20 s is not sent, and the move ends `TimedOut`, so a capture
  longer than the limit adds only what follows to its length. The frozen time a completed move
  reports (`frozen_millis`) is what the limit covers, from the start of the capture to the
  acknowledgement, not what a waiting request experienced. The source does not let its unit serve
  again on its own clock, as its `CompleteMove` may already be committed.
- A move the source gives up says why. A call to the target that runs out of time, on the
  source's clock or the target's, is `TimedOut`. A target that refuses the move, cannot be
  reached or fails otherwise is `TargetFailed`, with any other status. That includes a `Prepare`
  refused (`FailedPrecondition`) because the target cannot run the component: a start that timed
  out on a loaded machine, or a host error there, says nothing about whether the unit can move,
  and a drain tries a `TargetFailed` unit again. `NotMovable` comes only from the source's own
  capture.
- The target answers only while its own state shows that move, by id, in progress towards it,
  and the caller is the machine the app is placed on. It waits up to 2 s for its state to catch
  up. A snapshot for any other move, or for one that is over, is refused with
  `FailedPrecondition` before it is read. `Receive` of a move it already holds answers success
  without doing anything.
- The target restores one snapshot at a time. A `Receive` is checked before it waits for its
  turn, so a call that would be refused holds up no other, and checked again when the turn
  comes. The source's 20 s ends a move: its `Receive` call has what is left of them after the
  capture, and a call that runs out of time drops the restore on the target, which leaves nothing
  loaded. The target gives a restore 20 s too, and answers `DeadlineExceeded`, only so that its
  turn is always released: no source waits for a restore longer.
- The leader aborts a move that has been in progress for more than 120 s (`TimedOut`), counted
  on the leader's own monotonic clock from when it first saw the move; a new leader starts the
  count again. `started_at`, in the state and the status, is the wall clock of the machine that
  proposed the move. No rule of the state depends on it: it serves only for that machine to
  recognize its own proposal.
- Only the replicated state says which machine serves. `UnitService` never makes a unit serve;
  each machine's reconciler does that when the state places the app on it.

## Commands and the status

A command is what `Propose` carries and the log replicates (`Command` in `state.proto`):
`Found`, `Commission`, `AdmitMachine`, `MarkMachineDown`, `DrainMachine`, `FinishDrain`,
`DeployApp`, `PlaceUnit`, `NoteUnitRestart`, `BeginMove`, `CompleteMove` and `AbortMove`.
Operators reach only `Commission`, `Deploy`, `Decommission` (which proposes `DrainMachine`) and
`Move` (which proposes `BeginMove`); the
leader proposes `PlaceUnit`, `MarkMachineDown`, the `AbortMove` of a move that took too long and,
for a drain, `BeginMove` and `MarkMachineDown`; a machine proposes `NoteUnitRestart`, as the
source of a move `CompleteMove` or `AbortMove`, and, when it drains, `FinishDrain` for itself.

Of the three commands that retire a machine, an operator proposes `DrainMachine`, through any
machine; a machine proposes `FinishDrain` for its own node alone; and only the leader proposes
`MarkMachineDown`, on itself. `Propose` relays the rest of a machine's commands to the leader and
refuses with `PermissionDenied` a `FinishDrain` that names a node other than the calling
machine's, and any `MarkMachineDown`: the leader's own proposals never pass through `Propose`.
What else a machine's certificate may propose is not narrowed yet.

- A placement is a machine and an *incarnation*, a number from a counter in the state that only
  grows. `PlaceUnit`, and `DeployApp` of an app that is already placed, take the next one. A
  machine runs a unit under one incarnation and replaces it, and its state, when the placement's
  incarnation changes, so deploying the same file again starts the unit empty.
- `NoteUnitRestart` says that the machine restarted the unit that ran under `incarnation`, why
  (`RestartReason`: crashed, out of memory, or a request stuck past its deadline) and when
  (seconds since the Unix epoch, read by that machine). It is rejected unless the app's
  placement still has that incarnation. The last one is kept for each app and dropped when the
  incarnation changes or the machine is marked down.
- The status (`AppStatusLine` in `operator.proto`) carries that last restart as `last_restart`,
  absent when there is none. `bi mainframe status` prints it as a time of day in UTC and plain
  words; `--json` carries `incarnation`, `reason` and `at`.
- One majority rule guards a voter's leaving (`State::can_stop_voting`): in every voter set in
  force that holds the machine (the voters, and `replaced_voters` while a change of voters is
  half done), the other voters that count must be more than half the set. A machine that is not
  a voter always passes.
- `DrainMachine { node }` means, by the machine's status:
  - `Up`: refused, with the reason, unless the other voters that are `Up` or `JOINING` are a
    majority. Otherwise the machine becomes `DRAINING` and its `MachineRecord` gains a
    `DrainRecord` listing each app placed on it then. A move towards it ends `Superseded`; a
    move away from it goes on. A draining machine still runs its units and still votes, and the
    failure detector marks it down as any other, but nothing is placed on it, `BeginMove`
    towards it is rejected and it is never made a voter. No time is recorded: the leader counts
    a drain's limit on its own clock.
  - `JOINING`: marked down, as `MarkMachineDown` does, with no `DrainRecord`.
  - `DRAINING` or `DOWN`: nothing changes, and the command is applied.
  - An unknown node is rejected.
- `FinishDrain { node }` is applied only while the machine is `DRAINING`, no unit is placed on it,
  no move is in progress to or from it, and the other voters not `DOWN` are a majority; it then
  does what `MarkMachineDown` does. The checks are made when the command is applied, not by its
  proposer, because a move may end, or a voter go down, between the two. `MarkMachineDown` of a
  draining machine works as on any other. A machine that went down from draining keeps its
  `DrainRecord`.
- A `DrainRecord` keeps, for each app (`DrainedApp`), what became of it (`AppFate`), written
  when it happens:
  - `staying`, still placed on the machine, with `given_up`, the reason the last move away from
    it ended without completing, absent while none has;
  - `moved`, with `to`, the machine a move away from it completed to; a move already in
    progress when the drain began counts;
  - `left`, the machine went down with the app still placed on it, with the last `given_up`.

  Nothing after that changes a fate: a later move, or deploying the app again, is not the
  drain's. Each app is listed once, in name order.
- The status (`MachineStatusLine` in `operator.proto`) carries the `DrainRecord` as `drain`,
  absent for a machine that never drained. `bi mainframe status` prints `draining` and, for a
  machine that drained, each app's fate, such as `api staying (busy), db left behind, web moved to
  machine-2`; `--json` carries `drain.apps`, each fate as `Staying`, `Moved` or `Left`.
- `Status.replaced_voters` is the voter set being replaced while a change of voters is half
  done, absent otherwise. `bi mainframe status` then says that a change of voters is under way.

## A drain

`OperatorService.Decommission { name }` proposes `DrainMachine` for the one machine of that
name that is not down, and never `MarkMachineDown`: what `DrainMachine` does depends on the
machine's status, as above. It answers the outcome and `node`, the machine it proposed for. A
name whose machines are all down answers applied with no `node`; an unknown name is `NotFound`;
a name that more than one machine not down has is rejected. A drain that would leave the voters
without a majority is rejected with the reason, which says what to do: add a machine, or wait
until the voter retired before has been replaced.

`bi machine decommission <name>` prints a rejection and exits with a failure. When the answer
carries no `node` it prints `<name> is down already` and succeeds. Otherwise it prints
`decommissioning <name>, node <id>` and follows that node, and only that node, in the status
until it is down, at most 200 s. A machine of the same name that joins meanwhile, as one started
again does, is not followed: when one is not down once the node is, `bi` adds a line saying so
and that the command can be run again for it, and still succeeds. It prints from the node's
`DrainRecord` alone, for each app of the drain, one of:

- `<app> moved to <machine> with its state`;
- `<app> restarted fresh on <machine>: <reason>`, where the machine is where the app is placed
  now;
- `<app> is waiting for a machine`, when it is placed nowhere yet, after waiting up to 10 s for
  the leader to place it (an election comes first when the machine that went down led).

`bi` asks the endpoints in order for each status, so a person gives it more than one: the machine
it asks may be the one that stops. A read that fails is remembered. When the 200 s pass and the
last attempt did not get an answer, the message says that no machine has answered for so many
seconds and gives the last status as what was last seen, and does not say the drain goes on. The
exit status is a success only when the node was seen down.

What happens, in order:

1. `DrainMachine` makes the machine `DRAINING`. Nothing is placed on it from then on.
2. The leader moves its units away, one at a time: for each draining machine it proposes at most
   one command at a pass (every second, or when the state changes). It is a `BeginMove`, with the
   next move id, of one unit to the machine placement would choose; the source machine carries
   the move out and proposes its `CompleteMove` or `AbortMove` as for any move. While any move is
   in progress in the mainframe, whatever its app, the leader proposes no `BeginMove` for a
   drain: the state would reject it. A unit whose move was given up as `Busy`, `TargetFailed` or
   `TimedOut` is tried again 2 s after the leader first saw that move ended, counted on its own
   monotonic clock; the time the `AbortMove` carries, read from the source's clock, is not
   compared. A new leader counts the 2 s again. The unit tried longest ago goes first. A unit
   whose move from this machine, in this drain, was given up as `HoldsHandles`, `Full` or
   `NotMovable` is not tried again. The leader reads that from the `DrainRecord`: a move given
   up before the drain does not count.
3. The leader proposes `MarkMachineDown` instead, and the units start fresh elsewhere as for a
   machine that died, when no other machine is `Up`, when only units that cannot be moved are
   left, or when the drain has lasted more than 120 s, a move in progress or not. The 120 s are
   counted on the leader's own monotonic clock from when it first saw the drain; a new leader
   starts the count again. The leader never proposes `FinishDrain`. It proposes this
   `MarkMachineDown` only while the other voters not `DOWN` are a majority without the machine,
   the rule `FinishDrain` is held to; otherwise it proposes nothing and the drain stays under
   way. The leader asks this of the state it applied; the state does not ask it again when
   `MarkMachineDown` is applied, because the failure detector proposes the same command and
   must still be able to mark down a voter that died.
4. When the state shows the machine `DRAINING` with no unit placed on it and no move to or from
   it, the machine itself closes admission. Admission and the count of requests let in are one
   value, changed in one step, so no request is let in after it closes: one that arrives on an
   app's port, from another machine to `/unit/`, or from a call of another app, is answered 503
   with `retry-after: 1` (and `connection: close` on an app's port). The machine closes its app
   ports and tells every app connection to finish: the request it serves is answered, the
   answer is written, and the connection closes; an idle one closes at once. It then waits, at
   most 65 s, until no request it let in is in flight and every app connection has closed after
   its last write. A request it passes on to the unit's new home counts until its answer has
   been handed on.
5. It then proposes `FinishDrain` for itself, again every second while the state still shows it
   draining. Nothing is let in while admission is closed, and the state places nothing on a
   draining machine and moves nothing to it, so an empty draining machine stays empty and quiet
   and no proposal needs another wait. Admission is never opened again: a draining machine only
   goes down.
6. Only a machine marked down stops: it stops at once, with every connection. That is why the
   machine is not marked down before the answers it owes are written.

While another voter is down and not yet replaced, the state rejects `FinishDrain`; the machine
stays empty with admission closed and proposes again every second until the replacement is
done. Its log says so at info once, with the state's reason, and again when the finish is
accepted.

Two limits, then: 120 s for the leader to give up on a drain, counted from when it first saw it,
and 65 s for the machine to wait for what it let in, counted from when admission closed. A
request that outlasts the second, or an answer read more slowly, is cut off with the machine, as
one cut off by a machine that died.

One more limit remains. The answer to a request another machine passed on to `/unit/` is handed
to the HTTP/2 connection between the two machines, and its last frames can still be in that
connection's write buffer when the drained machine stops, so the client sees a cut-off answer
from the machine it called. Clients that call a machine being decommissioned should treat a
cut-off answer like any failed request and retry it if it is safe to repeat.

## The gate

`gate` in `crates/machine/src/transport.rs` decides, before any body is read, whether a request
reaches a handler. Nothing is reachable unless listed. A path under `/bigiron.v1.` reaches the
gRPC service only when all five hold; otherwise the gate answers itself with an empty body:

1. the path is exactly a listed method, with no query (else 404);
2. the caller may call that method (else 403);
3. the request is a POST (else 405);
4. `content-type` is `application/grpc` or `application/grpc+proto` (else 415);
5. `grpc-encoding` is absent or `identity` (else 415).

So the Connect protocol, Connect GET, gRPC-Web and compressed bodies are never reached. Any
other path is a raw route, such as `/unit/`, and gets 404 unless a route lists it.

## Limits and time limits

- Message limit: 64 KiB unless a method needs more. `Deploy` 17 MiB (a 16 MiB component and
  room to spare); `Propose` 17 MiB (one command); `AppendEntries` and `InstallSnapshot`
  256 MiB (a whole snapshot, or a batch of at most 8 commands with an app each; a build-time
  assertion keeps 8 `Propose` messages within the limit); `UnitService.Receive` 96 MiB (a unit
  at its cap of 64 MiB, its code and the header). A message over its limit is refused with
  `ResourceExhausted`, which the sender logs as a warning and retries as a network error.
- Server time limit: 30 s when a caller sends none, at most 120 s when it does. Both cover
  receiving the request, so a caller that stalls is cut off.
- Consensus calls: openraft's short limit for heartbeats and votes, 60 s when a call carries
  entries or a snapshot. The same value goes to the server as the call's time limit, so both
  ends stop. A failure to reach the named machine makes openraft back off; any other failure is
  a network error it retries.
- Unit calls: `Prepare` 60 s (it freezes nothing; with the 20 s below and 30 s of room it fits
  inside the leader's 120 s limit for a move, and inside the server's 120 s maximum), and
  `Receive` what is left of 20 s since the capture began, both as the call's time limit.
  No `Receive` is sent when less than 5 s is left.
- `bi` and a joining machine allow 15 s per attempt at each endpoint. `bi` makes one attempt, at
  one endpoint, to send `Move`.

## Headers between machines

An app request that a machine passes to the machine that has the unit travels as an ordinary
HTTP request to `/unit/<app>/<original path and query>`, on the same mutual-TLS port. It
carries headers that begin `x-big-iron-`, which a machine removes from every request that
arrives on an app's port, so a client cannot send them:

| header | set by | meaning |
| --- | --- | --- |
| `x-big-iron-incarnation` | the machine passing the request on | the incarnation of the placement it routed by; the receiver waits for its state to reach it |
| `x-big-iron-forwards` | the machine passing the request on | how many times the request has been passed on; it is refused after 4 |
| `x-big-iron-wait-ms` | the machine passing the request on | how long the request may still wait, in milliseconds |
| `x-big-iron-machine` | the machine whose unit answered | the answering machine's name, on the response |

A machine removes the headers of the client's connection, including those its `connection` header
names, before it adds any of these, so a client cannot have one removed.

A request may wait 25 s in all, from its arrival at the first machine. `x-big-iron-wait-ms`
carries what is left as a length, because the clocks of two machines cannot be compared, so the
time to connect to the next machine and to cross to it is not counted: the wait can exceed 25 s
by that much for each time the request is passed on.

The headers of a message between machines have one limit, on every path an app's request or
answer takes: an outside request passed on, a call, and the answer to either, in both directions.
It is what HTTP/2 counts for the headers (each name and value and 32 bytes a header): 164 KiB,
a guest's 32 KiB of header names and values, 4096 names at 32 bytes each, and 4 KiB for the
headers the machines add. Both ends of every connection between machines advertise it, so a
header that a unit can set or be sent is carried the same whether its app's unit is on the
machine the request entered or on another. An app's port, which speaks HTTP/1.1, counts the
headers of a request the same way and answers 431 when they come to more than 160 KiB, the limit
less the room for the headers the machines add, so that a request it accepts is never too large
to cross, and is refused the same whichever machine has the unit.

The calls of `UnitService` use no such headers: they are gRPC, and name the move in the message.

## Where things live

    proto/bigiron/v1/identity.proto      keys, certificates, digests, the authority
    proto/bigiron/v1/state.proto         machine info, commands, outcomes, the state
    proto/bigiron/v1/consensus.proto     ConsensusService and the openraft messages
    proto/bigiron/v1/join.proto          JoinService
    proto/bigiron/v1/operator.proto      OperatorService and the status
    proto/bigiron/v1/unit.proto          UnitService
    buf.yaml, buf.gen.yaml               lint rules and the generation template
    crates/proto/src/generated/          generated code, never edited by hand
    crates/identity/src/wire.rs          identity types to and from messages
    crates/mainframe/src/wire.rs         commands, outcomes, the state
    crates/mainframe/src/wire/api.rs     status, join and operator requests and answers
    crates/mainframe/src/raft/wire.rs    openraft messages
    crates/machine/src/transport.rs      the gate, limits, time limits, peer clients
    crates/machine/src/consensus.rs      ConsensusService and its client
    crates/machine/src/join.rs           JoinService and the joiner
    crates/machine/src/operator.rs       OperatorService
    crates/machine/src/unit_service.rs   UnitService, the target's half of a move
    crates/machine/src/moves.rs          the source's half of a move
    crates/bi/src/client.rs              the operator's client

Each crate converts its own types. The rest of the code uses the domain types; a message exists
only at the edge. Generated types print bytes fields in full, and the state can hold the
authority's private key, so never format a message with `{:?}` or pass one to a log macro.

## Adding a method

1. **Schema.** Add the `rpc` and its request and answer messages to the service's `.proto`
   file. Schema rules: edition 2023 with implicit presence; an optional value is a message
   field or a field marked `features.field_presence = EXPLICIT`; every enum starts with an
   `*_UNSPECIFIED` value that conversion refuses; addresses are IP bytes and a port; maps are
   repeated key and value messages in key order. Do not name a method `Config`, `New` or
   `Register`.
2. **Generate.** Run `cargo xtask generate`. It fetches `buf` and its plugins into
   `target/tools/`, lints the schema and rewrites `crates/proto/src/generated/`. Check the
   result in. `cargo xtask check`, and a CI job, fail when the checked-in code is stale.
3. **Conversion.** In the crate that owns the type, `From` to build a message and `TryFrom` (or
   `from_message`) to read one back. Replicated data (anything that enters the log) checks only
   that a value is representable, never a rule of `State::apply`, and round-trips exactly.
   Requests from outside are converted and then validated by the handler.
4. **Handler.** Implement the generated trait method in the machine crate. A handler that needs
   the caller reads `Caller` from `ctx.extensions()` and answers `PermissionDenied` if it is
   missing or wrong.
5. **Gate entry.** Add a `GrpcMethod` with the method's path, who may call it and its message
   limit to the service's list (`METHODS`, or `METHOD` for `Join`), registered in
   `crates/machine/src/machine.rs`. Without it the gate answers 404; `serve` fails if a
   listed method has no handler.
6. **Client.** Call it through the generated client with `Protocol::Grpc`, a time limit in
   `CallOptions`, and an answer limit if the answer can exceed 64 KiB.
7. **Tests.** A round-trip test for each new conversion, including values `apply` rejects; a
   test that the gate refuses the wrong caller; and a test of the method end to end over the
   real listener, as in `crates/machine/tests/`.
