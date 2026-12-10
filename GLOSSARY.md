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
| enrollment string | A one-time code that lets a new machine or operator join a mainframe. |
| leader | The machine currently allowed to change the mainframe's shared state. The mainframe picks it; operators never choose it. |
| voter | A machine that counts towards the majority the mainframe needs to change its shared state. A mainframe has an odd number of voters; other machines belong to it and run apps without voting. |
| up, down | A machine's recorded status. A machine marked down is out of the mainframe for good and stops itself when it learns of it; the same device joins again as a new machine. |
| authority | The mainframe's own certificate authority: the key that signs every machine's and operator's certificate. Its fingerprint identifies the mainframe. |
| post-quantum | Secure against an attacker with a large quantum computer, including one who records traffic today to decrypt later. All of Big Iron's cryptography is post-quantum. |

Only "mainframe" is themed. Everything else uses plain words.
