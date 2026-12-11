# Glossary

The words Big Iron uses, in code, documents and pull requests. One word per
idea: if a term here fits, use it instead of a synonym.

| Term | Meaning |
| --- | --- |
| mainframe | All the machines joined together. What other systems call a cluster. |
| machine | One device running Big Iron: a PC, a Mac, a phone, or a virtual machine. |
| unit | The smallest thing the scheduler places and moves: one running WebAssembly component. |
| app | A named set of units, deployed and addressed as one thing. |
| placement | The scheduler's decision about which machine runs a unit. |
| move | Relocating a unit to another machine. |
| operator | The person managing a mainframe. |
| `bi` | The operator's command-line tool. |
| `big-iron` | The program that runs on every machine. On a machine it is the first process the kernel starts. |
| join address | Where a mainframe is and how to recognise it: the authority's fingerprint and the addresses of its machines. Public; a new machine is started with it. |
| join code | Twenty characters a new machine derives from the key it made at boot and shows on its console. Public, and different on every boot. |
| commission | What an operator does to a join code read off a machine's console: for 15 minutes, the one machine whose key has that code may join. Nothing secret is handed over. |
| admit | What the mainframe does to a commissioned machine that asks to join: record it and issue its certificate. |
| decommission | What an operator does to retire a machine for good. It is marked down; to come back it is started again and commissioned like any new machine. |
| leader | The machine currently allowed to change the mainframe's shared state. The mainframe picks it; operators never choose it. |
| voter | A machine that counts towards the majority the mainframe needs to change its shared state. A mainframe has an odd number of voters; other machines belong to it and run apps without voting. |
| up, down | A machine's recorded status. A machine marked down is out of the mainframe for good and stops itself when it learns of it; the same device joins again as a new machine. |
| authority | The mainframe's own certificate authority: the key that signs every machine's and operator's certificate. Its fingerprint identifies the mainframe. |
| post-quantum | Secure against an attacker with a large quantum computer, including one who records traffic today to decrypt later. All of Big Iron's cryptography is post-quantum. |

Only "mainframe", "commission" and "decommission" are themed. Everything else
uses plain words.
