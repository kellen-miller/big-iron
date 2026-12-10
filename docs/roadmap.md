# Big Iron roadmap

Big Iron is an operating system you install on every device you own. The
devices join into one mainframe, and you run apps on it without knowing or
caring which device does the work. Big Iron places each app, moves it when
that helps, and restarts it elsewhere when a device fails.

The motivating case is a pile of old Macs, PCs and phones that should behave
like one large home server.

## How to read this

- Plans are done in order. Each ends with something you can see working.
- Only the current plan has a detailed build plan. Later plans are a
  direction; their scope and order are revisited when they start.
- Everything listed here is intended. Nothing is here as a maybe, although
  some items depend on research that may change their shape (see "Open
  research and known limits").

Terms: a **machine** is one device running Big Iron. The **mainframe** is all
the machines joined together. A **unit** is the smallest thing the scheduler
places and moves: one running WebAssembly component. An **app** is a named
set of units. `bi` is the command-line tool.

## Rules for every plan

- **Post-quantum cryptography only.** Every use of public-key cryptography
  must stay secure against a large quantum computer: hybrid ML-KEM key
  exchange, and ML-DSA or hash-based signatures. This covers connections
  between machines and with operators (plan 1), and later disk encryption,
  signed images and upgrades, the remote-access tunnel, backups and logins.
  A classical algorithm is allowed only where the other side is outside our
  control, such as the certificates web browsers accept, and each such case
  is listed under "Open research and known limits".

## Stage A: a working mainframe

**Plan 1. A mainframe that keeps an app running.** *(current)*
Three virtual machines of mixed CPU types boot the Big Iron image and form a
mainframe. You deploy a WebAssembly app, reach it through any machine, and it
restarts on another machine when its machine is killed.

**Plan 2. Live movement.**
A running unit moves between machines, including between CPU types, without
restarting. Units call each other wherever they run. The scheduler starts
making real placement decisions.

## Stage B: real devices at home

**Plan 3. Real hardware.**
Install to disk on real PCs and Intel Macs from a USB stick. The mainframe's
state survives a power cut. Big Iron upgrades itself on every machine and
rolls back a bad upgrade. A small stable core of machines holds the
mainframe's state while other devices come and go, sleep, and run on battery.
New devices join by network boot or by scanning a code. An installed machine
reads its settings from a TOML file on its disk, in place of the kernel
command line that plan 1 uses. Releases are built and published, including
what distributing a Linux kernel requires.

**Plan 4. Storage.**
Apps keep data across restarts and moves. Every disk joins one replicated
pool with fast and slow tiers. The mainframe's state and app data can be
backed up and restored.

**Plan 5. Networking and remote access.**
Devices on Wi-Fi and on other networks. A built-in tunnel so you can reach
your apps from outside. Names and automatic HTTPS for every app, and one
login across them.

**Plan 6. Security and people.**
Remove a lost or stolen device. Rotate certificates. App secrets, isolation
between apps, signed images and disk encryption. Accounts and quotas for a
household.

## Stage C: running everything

**Plan 7. Containers.**
Existing home-server apps run unmodified as standard containers, the
fallback when an app is not available as WebAssembly. Import a Docker Compose
file.

**Plan 8. Visibility and self-healing.**
Logs, metrics and a web dashboard. Big Iron predicts a failing disk and
drains a dying machine before it fails.

**Plan 9. App catalogue.**
One-click install and automatic updates for common home-server apps.

**Plan 10. Built-in services.**
A database, key-value store, queues, scheduled jobs and object storage that
any app can use.

**Plan 11. Developer tools.**
A unit SDK, an app description format, a registry, versioned rollouts and
rollbacks, a local simulator (`bi dev`), record-and-replay debugging,
tracing, and documentation.

## Stage D: the smart scheduler

**Plan 12. Scheduler depth.**
Resource accounting, priorities, scaling units up and down, replicated units
for zero downtime, and benchmarks that show the scheduler's decisions are
good.

**Plan 13. Energy.**
Idle machines sleep and wake on demand. Work goes where it costs the least
power and heat. Laptop and phone batteries act as a built-in UPS: on a power
cut, units move to battery-backed machines.

**Plan 14. Learned placement.**
The scheduler predicts from workload history.

## Stage E: every device, every resource

**Plan 15. More devices.**
Apple Silicon Macs, Android phones, Raspberry Pi and other small boards,
RISC-V, and routers.

**Plan 16. Devices that cannot be reinstalled.**
A browser tab or companion app joins the mainframe as a limited machine, so
an iPhone or a work laptop can still contribute.

**Plan 17. Device hardware as shared resources.**
Cameras, microphones, GPS and sensors become available to apps. Old tablets
become displays. A phone's cellular connection becomes backup internet.

**Plan 18. Pooled GPUs and AI chips.**
Local AI and media transcoding run across the mainframe's accelerators.

## Stage F: beyond one home

**Plan 19. Sharing and federation.**
A friend lends a laptop to your mainframe. Two mainframes back each other up
off-site. A rented cloud machine joins temporarily when you need more.

**Plan 20. Streaming.**
A desktop or a game runs on the mainframe and streams to any screen.

## Stage G: hard compatibility

**Plan 21. Import tooling.**
Rebuild existing software for WebAssembly where that is possible, so it
gains live movement.

**Plan 22. Memory splitting.**
Programs larger than one device, or unmodified multi-threaded programs,
spread across devices. This buys compatibility and size, not speed. The
page-coherence protocol in `specs/PageCoherence.tla` is the starting point.

## What makes Big Iron different

Plans 13, 16, 17 and 18, plus pooled storage in plan 4, are what no existing
home-server system offers: batteries as a UPS, energy-aware placement,
devices that join without being reinstalled, device hardware as shared
resources, and pooled accelerators. Earlier plans must not make these harder.

## Open research and known limits

- Live movement between CPU types (plan 2) and memory splitting (plan 22)
  are research-grade. They may take a different shape.
- A browser tab as a machine (plan 16) is plausible because units are
  WebAssembly, but unverified.
- iPhones and iPads cannot run another operating system. They can only join
  through plan 16.
- Android phones need an unlockable bootloader and mainline Linux support
  for the model. Apple Silicon Macs depend on Asahi Linux, which covers some
  chips. Both to be re-checked when plan 15 starts.
- WebAssembly has little access to GPUs today (plan 18).
- Classical cryptography that remains: app ports are plain HTTP until plan 5.
  From then on, HTTPS for apps can use post-quantum key exchange, but the
  certificates that browsers trust are still classical everywhere, so a
  browser's check of who it is talking to stays classical until certificate
  authorities change. Single sign-on standards (plan 5) are classical today.
- Apps cannot call out to the network in plan 1. Calls between units arrive
  with plan 2 and stay inside the mainframe's post-quantum connections. Calls
  to servers on the internet (plan 5) can use post-quantum key exchange where
  the server offers it, but have to accept the classical certificates the
  public web uses.

## Not planned

- Kubernetes compatibility. Big Iron has its own orchestrator.
- A custom programming language. Big Iron is written in Rust.

## Background

Big Iron was first framed as a TidalScale-style hyperkernel: one virtual
machine spread over many computers. That research remains in `docs/` as
background for plan 22 and is not the current direction.
