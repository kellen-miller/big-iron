# Big Iron

Big Iron is an operating system you install on every device you own. The
devices join into one mainframe, and you run apps on it without knowing or
caring which device does the work. Big Iron places each app, and when a
device fails it restarts the app on another one.

## What plan 1 proves

Three virtual machines of two CPU types (ARM and Intel) boot the Big Iron
image and join into one mainframe. The `bi` tool deploys a WebAssembly web
app, which answers through every machine. The machine running the app is then
killed without warning; the mainframe marks it down, starts the app on
another machine, and the app answers again through both survivors. Machines
and the operator talk to each other over post-quantum TLS only.

## Prerequisites

- [mise](https://mise.jdx.dev); run `mise install` for the pinned tools (Java
  for the TLA+ specs).
- Rust through `rustup`; `rust-toolchain.toml` picks the version and targets.
- QEMU (`brew install qemu` on macOS, `qemu-system-arm` and
  `qemu-system-x86` on Debian or Ubuntu).

Everything else, such as zig, `cargo-zigbuild` and the pinned Linux kernel,
is fetched into `target/` on first use.

## The acceptance test

    cargo xtask acceptance

The first run builds both images and takes several minutes. It ends like
this (which machine gets the app, and the time, vary):

    acceptance: 3 machines booted (aarch64, aarch64, x86_64)
    acceptance: mainframe formed, 3 voters
    acceptance: app hello placed on machine-2
    acceptance: hello answered through machine-1, machine-2, machine-3
    acceptance: app counter placed on machine-3
    acceptance: counter answered 1, 2, 3 through machine-1, machine-2, machine-3
    acceptance: app counter placed on machine-3
    acceptance: counter starts again from 1 when deployed again
    acceptance: moved counter from machine-3 (x86_64) to machine-1 (aarch64), frozen 1.1 s
    acceptance: 28 calls across the move, 0 failed, counts unbroken, answered by machine-3 then machine-1, longest wait 0.9 s
    acceptance: counter holds 16 MiB intact on machine-1
    acceptance: moved counter from machine-1 (aarch64) to machine-3 (x86_64), frozen 3.1 s
    acceptance: 68 calls across the move, 0 failed, counts unbroken, answered by machine-1 then machine-3, longest wait 3.1 s
    acceptance: counter holds 16 MiB intact on machine-3
    acceptance: app front placed on machine-2
    acceptance: front on machine-2 called counter on machine-3: counter=101
    acceptance: a call outside the mainframe was refused
    acceptance: 4 machines up
    acceptance: machine-1 led when the drain of machine-1 began
    acceptance: machine-1 stopped by itself (exit status: 0)
    acceptance: decommissioned machine-1; counter moved to machine-3 with its state: counter=105
    acceptance: front on machine-4 called counter: counter=106
    acceptance: voters are machine-2, machine-3, machine-4
    acceptance: counter answered 107 on machine-2 before the kill
    acceptance: killed machine-2
    acceptance: app hello placed on machine-3
    acceptance: counter restarted from 1 after its machine was killed
    acceptance: hello answered through machine-3, machine-4
    acceptance: recovered in 17 s
    acceptance: passed

The second app, `counter`, keeps a count in memory. It shows that a unit
keeps its state between requests, through whichever machine they enter, that
deploying it again starts it from 1, and that a counter whose machine is
killed starts from 1 on another machine. The run moves the counter onto the
machine it then kills, so that last line appears every time.

The third app, `front`, answers `GET /` with what `http://counter.internal/`
says, an ordinary HTTP call by name. The run puts `front` on a different
machine from the counter (moving it with `bi app move` if it was placed
beside it), calls it through the machine that runs neither, and requires it
to answer with the next count. Its `/outside` calls a host that is not an
app, which must be refused.

The two `moved` lines show the counter moving, with 16 MiB of state, from a
machine of one CPU type to a machine of the other and back, with `bi app move`.
Four callers send `/slow?ms=200` back to back through the third machine, so a
request is always in flight. The run requires every call to be answered 200,
the counts to run on with no repeat and no gap, the answering machine to change
once per move, and at least one request to have arrived while the old machine
still served, waited through the move and run on the new one. After each move
the counter reads all 16 MiB back on the new machine and requires every byte to
be what was put there.

Each move prints two times. `frozen` runs from the start of the counter's
capture to the new machine's acknowledgement of the snapshot; it does not cover
what follows, which is the mainframe committing the move, the new machine
starting to serve and requests being sent its way. The run requires it to be
at most the 20 s limit. `bi app move` prints it in milliseconds below a second
(`frozen 42 ms`) and in seconds from a second on (`frozen 1.4 s`). `longest wait`
is the longest any caller waited for an answer during the move, less the 200 ms
the call itself takes.
One of the machines is emulated on any host, which makes the move toward or
from it the slow one.

Then a fourth machine of the host's CPU type joins and is commissioned like the
others; it does not vote. The run always decommissions the founder, the
machine `bi connect` stored and the first to lead, while it runs the counter:
it moves the counter onto the founder first if it is elsewhere, and prints which
machine led when the drain began. `bi machine decommission` is given every
endpoint, as `bi deploy`, `bi app move` and `bi mainframe status` are, since the
machine it talks to may be the one that stops; it must print the founder's node
and that the counter moved to another machine with its state, and that the
founder is down. The run then requires the founder to have printed on its
console that it was marked down and its QEMU process to have exited by itself
(it never stops it, so a machine that is only said to be down is not taken for
one that stopped). The counter answers the next count from its new machine,
`front` answers with the one after, and the run waits until every survivor
reports the voters to be the three machines that remain and no change of voters
under way: while one is, the majority of the voters being replaced is still
needed. From here on `bi` is given the survivors' endpoints only. Those three
are what the fail-over below starts from.

Before the run kills a machine, it moves the counter onto the machine that runs
`hello`, which sets up the fail-over and is not the proof of a move. If `bi`
reports that move given up because it took too long (it can land on the
emulated machine seconds after that machine became leader), the run says so and
tries it once more, and fails if the second is given up too. No other move is
tried again. It then has the counter count once more on that machine, so the
restart from 1 shows that the kill erased a count that was there.

Each run has its own directory, `target/acceptance/<time>/`. Machine
consoles and every `bi` command with its output are in `logs/`; the
operator file, which holds the operator's private key, is in `private/`.

`cargo xtask acceptance --keep` keeps the two survivors of the kill running after a pass.
It prints their forwarded addresses, the operator file and a `bi` status
command to paste, then waits for Ctrl-C and stops everything.

`cargo xtask check` runs every check CI runs.

## How the programs talk

Each machine listens on one port: mutual-TLS HTTP/2. Machines and `bi` talk
over it in gRPC, with protobuf messages for consensus, joining and the
operator's commands, defined in `proto/bigiron/v1/`. An app's own HTTP passes
through unchanged. [docs/wire.md](docs/wire.md) has the rules and how to add
a method.

After changing a `.proto` file, regenerate the code in
`crates/proto/src/generated/` and check it in:

    cargo xtask generate

`cargo xtask check` fails when the generated code is stale.

## A mainframe by hand on one computer

No virtual machines: each machine is the `big-iron` program on its own port.
Run each command in its own terminal, from the repository root.

    cargo run -p bi -- init --name me

This prints `bi.operator=me:<key>`. Start the first machine with that value:

    cargo run -p big-iron -- --name a --listen 127.0.0.1:7443 --found --operator 'me:<key>'

It prints `big-iron: founded a new mainframe join=<join address>`. Collect
the operator's certificate:

    cargo run -p bi -- connect '<join address>'

Start a second machine. It prints `waiting to be commissioned ... code=<code>`
and waits until the operator lets it in:

    cargo run -p big-iron -- --name b --listen 127.0.0.1:7444 --join '<join address>'
    cargo run -p bi -- machine commission '<code>'

A third machine joins the same way, on port 7445. Then deploy the demo app:

    cargo run -p bi -- mainframe status
    cargo xtask app
    cargo run -p bi -- deploy hello target/apps/hello.wasm --port 8080
    curl -i http://127.0.0.1:8080/

The `x-big-iron-machine` header names the machine that ran the app. On one
computer only one machine can listen on port 8080; the others log that the
port is in use and keep running.

`bi` keeps its operator file in `~/.config/big-iron/operator.toml`; pass
`--config <path>` or set `BI_CONFIG` to use another.

## Known limits

- Machines' clocks must agree to within a day. A certificate is valid from one
  day before the issuing machine's clock, and each machine checks certificates
  against its own clock. A machine whose clock is far off, such as one with no
  battery-backed clock that starts in 1970, cannot join, or issues certificates
  others refuse. Plan 1 does not set the clock.
- All state is in memory, so a mainframe does not survive all its machines
  stopping.
- A machine that has fallen behind the mainframe but still hears its heartbeats
  keeps serving apps from its older state until it catches up.
- A unit's code runs on the same threads as the machine's own work, so a busy
  app can slow the machine.

## Where to read more

- [docs/roadmap.md](docs/roadmap.md): what is planned, in order, and the
  rules every plan follows (for one, post-quantum cryptography only).
- [docs/wire.md](docs/wire.md): how machines and `bi` talk, and how to add
  a method.
- [GLOSSARY.md](GLOSSARY.md): the words this project uses.
- [specs/](specs/): TLA+ specifications, checked in CI.

The other documents in `docs/` describe an earlier idea for this project, a
distributed hyperkernel. They are kept as background and do not describe what
is being built.

## Licence

Big Iron is source-available under the Fair Core License, version 1.0, with an
Apache 2.0 future licence (three-year variant). The authoritative text is
[LICENSE](LICENSE). In short:

- You may use, copy, modify and redistribute Big Iron for any purpose except
  offering it to others as a commercial product or service that competes with
  it.
- Each version also becomes available under the Apache License 2.0
  ([LICENSES/Apache-2.0.txt](LICENSES/Apache-2.0.txt)) three years after that
  version is published.
