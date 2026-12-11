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
| `OperatorService` | `GetStatus`, `Commission`, `Deploy`, `Decommission` | operators only |

Who is calling comes from the client's certificate: a machine, an operator, or anonymous.
Ordinary outcomes are fields of the answer (`Join` answers joined or waiting, `Propose` answers
an outcome or not-leader, `Deploy` answers applied or rejected). Errors are gRPC status codes:
`InvalidArgument` for a message that does not convert or a request that fails validation,
`PermissionDenied`, `NotFound`, `Unavailable` (try another machine or retry),
`ResourceExhausted` and `DeadlineExceeded`.

## Commands and the status

A command is what `Propose` carries and the log replicates (`Command` in `state.proto`):
`Found`, `Commission`, `AdmitMachine`, `MarkMachineDown`, `DeployApp`, `PlaceUnit` and
`NoteUnitRestart`. Operators reach only `Commission`, `Deploy` and `Decommission`; the leader
proposes `PlaceUnit` and `MarkMachineDown`, and a machine proposes `NoteUnitRestart`.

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
  assertion keeps 8 `Propose` messages within the limit). A message over its limit is refused
  with `ResourceExhausted`, which the sender logs as a warning and retries as a network error.
- Server time limit: 30 s when a caller sends none, at most 120 s when it does. Both cover
  receiving the request, so a caller that stalls is cut off.
- Consensus calls: openraft's short limit for heartbeats and votes, 60 s when a call carries
  entries or a snapshot. The same value goes to the server as the call's time limit, so both
  ends stop. A failure to reach the named machine makes openraft back off; any other failure is
  a network error it retries.
- `bi` and a joining machine allow 15 s per attempt at each endpoint.

## Where things live

    proto/bigiron/v1/identity.proto      keys, certificates, digests, the authority
    proto/bigiron/v1/state.proto         machine info, commands, outcomes, the state
    proto/bigiron/v1/consensus.proto     ConsensusService and the openraft messages
    proto/bigiron/v1/join.proto          JoinService
    proto/bigiron/v1/operator.proto      OperatorService and the status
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
