# Big Iron

Big Iron is an operating system you install on every device you own. The
devices join into one mainframe, and you run apps on it without knowing or
caring which device does the work. Big Iron places each app, moves it when
that helps, and restarts it elsewhere when a device fails.

The motivating case is a pile of old Macs, PCs and phones that should behave
like one large home server.

## Status

Early: nothing runs yet. The first plan builds a mainframe of three virtual
machines that keeps a WebAssembly app running when one machine is killed.

- [docs/roadmap.md](docs/roadmap.md): what is planned, in order, and the
  rules every plan follows (for one, post-quantum cryptography only).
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
