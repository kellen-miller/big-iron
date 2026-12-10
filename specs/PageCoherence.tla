--------------------------- MODULE PageCoherence ---------------------------
(***************************************************************************)
(* Coherence protocol for one guest physical page shared across the        *)
(* cluster.                                                                *)
(*                                                                         *)
(* Every page has a home node that keeps its directory: which nodes hold   *)
(* a copy and whether one of them holds it exclusively.  A node that       *)
(* faults on the page asks the home node for read or write access.  The    *)
(* home node serves one request at a time.  For a read it fetches the      *)
(* data from a current holder, which keeps a read-only copy.  For a write  *)
(* it invalidates every other holder first.  The data travels in the       *)
(* acknowledgements, through the home node, to the requester.              *)
(*                                                                         *)
(* Pages are independent, so one page is enough.  The data is abstracted   *)
(* to a version number that each guest write increments.                   *)
(*                                                                         *)
(* Assumed, and not modelled: messages are delivered exactly once, in any  *)
(* order; nodes do not fail; a node never drops a copy on its own.         *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets

CONSTANTS
    Nodes,      \* the machines in the cluster
    Home,       \* the node that keeps this page's directory
    MaxWrites   \* bound on guest writes; keeps the model finite

ASSUME NodesAssumption == IsFiniteSet(Nodes) /\ Nodes # {}
ASSUME HomeAssumption == Home \in Nodes
ASSUME MaxWritesAssumption == MaxWrites \in Nat

VARIABLES
    perm,       \* perm[n]: the access n's guest mapping allows
    copy,       \* copy[n]: version of the data n holds; unused while Invalid
    waiting,    \* waiting[n]: the request n has outstanding
    dir,        \* the home node's directory record
    txn,        \* the request the home node is serving
    msgs,       \* messages in transit
    latest      \* ghost: version produced by the most recent guest write

vars == <<perm, copy, waiting, dir, txn, msgs, latest>>

Versions == 0..MaxWrites

Message ==
    [type : {"ReadReq", "WriteReq", "Fetch", "Invalidate", "Ack", "Grant", "GrantAck"},
     node : Nodes,          \* the endpoint that is not the home node's directory
     version : Versions]    \* data carried by Ack and Grant; 0 otherwise

Msg(type, node, version) == [type |-> type, node |-> node, version |-> version]

Transaction ==
    [kind : {"Idle", "Read", "Write"},
     requester : Nodes,
     awaiting : SUBSET Nodes,   \* holders that have not acknowledged yet
     version : Versions,        \* data collected from acknowledgements
     granted : BOOLEAN]

Idle == [kind |-> "Idle", requester |-> Home, awaiting |-> {}, version |-> 0, granted |-> FALSE]

TypeOK ==
    /\ perm \in [Nodes -> {"Invalid", "Shared", "Exclusive"}]
    /\ copy \in [Nodes -> Versions]
    /\ waiting \in [Nodes -> {"None", "Read", "Write"}]
    /\ dir \in [mode : {"Shared", "Exclusive"}, holders : SUBSET Nodes]
    /\ txn \in Transaction
    /\ msgs \subseteq Message
    /\ latest \in Versions

Init ==
    /\ perm = [n \in Nodes |-> IF n = Home THEN "Exclusive" ELSE "Invalid"]
    /\ copy = [n \in Nodes |-> 0]
    /\ waiting = [n \in Nodes |-> "None"]
    /\ dir = [mode |-> "Exclusive", holders |-> {Home}]
    /\ txn = Idle
    /\ msgs = {}
    /\ latest = 0

-----------------------------------------------------------------------------
(* Guest activity on a node *)

\* A guest read faults on a page the node does not hold.
RequestRead(n) ==
    /\ waiting[n] = "None"
    /\ perm[n] = "Invalid"
    /\ waiting' = [waiting EXCEPT ![n] = "Read"]
    /\ msgs' = msgs \cup {Msg("ReadReq", n, 0)}
    /\ UNCHANGED <<perm, copy, dir, txn, latest>>

\* A guest write faults on a page the node does not hold exclusively.
RequestWrite(n) ==
    /\ waiting[n] = "None"
    /\ perm[n] # "Exclusive"
    /\ waiting' = [waiting EXCEPT ![n] = "Write"]
    /\ msgs' = msgs \cup {Msg("WriteReq", n, 0)}
    /\ UNCHANGED <<perm, copy, dir, txn, latest>>

\* A guest write succeeds locally.
Write(n) ==
    /\ perm[n] = "Exclusive"
    /\ latest < MaxWrites
    /\ latest' = latest + 1
    /\ copy' = [copy EXCEPT ![n] = latest + 1]
    /\ UNCHANGED <<perm, waiting, dir, txn, msgs>>

-----------------------------------------------------------------------------
(* The home node's directory *)

\* Start serving n's request.  A read fetches from one holder; a write
\* invalidates every holder but the requester.
HomeStart(n) ==
    /\ txn.kind = "Idle"
    /\ \E m \in msgs :
        /\ m.node = n
        /\ \/ /\ m.type = "ReadReq"
              /\ \E h \in dir.holders \ {n} :
                    /\ msgs' = (msgs \ {m}) \cup {Msg("Fetch", h, 0)}
                    /\ txn' = [kind |-> "Read", requester |-> n, awaiting |-> {h},
                               version |-> 0, granted |-> FALSE]
           \/ /\ m.type = "WriteReq"
              /\ LET others == dir.holders \ {n} IN
                    /\ msgs' = (msgs \ {m}) \cup {Msg("Invalidate", h, 0) : h \in others}
                    /\ txn' = [kind |-> "Write", requester |-> n, awaiting |-> others,
                               version |-> 0, granted |-> FALSE]
    /\ UNCHANGED <<perm, copy, waiting, dir, latest>>

\* Record a holder's acknowledgement and the data it carried.
HomeAck ==
    /\ \E m \in msgs :
        /\ m.type = "Ack"
        /\ m.node \in txn.awaiting
        /\ txn' = [txn EXCEPT !.awaiting = @ \ {m.node}, !.version = m.version]
        /\ msgs' = msgs \ {m}
    /\ UNCHANGED <<perm, copy, waiting, dir, latest>>

\* Every holder has acknowledged: grant the request.
HomeGrant ==
    /\ txn.kind # "Idle"
    /\ txn.awaiting = {}
    /\ ~txn.granted
    /\ txn' = [txn EXCEPT !.granted = TRUE]
    /\ msgs' = msgs \cup {Msg("Grant", txn.requester, txn.version)}
    /\ UNCHANGED <<perm, copy, waiting, dir, latest>>

\* The requester confirmed the grant: update the directory and take the
\* next request.  Waiting for the confirmation keeps a later Invalidate
\* from overtaking this Grant.
HomeFinish ==
    /\ txn.granted
    /\ \E m \in msgs :
        /\ m.type = "GrantAck"
        /\ m.node = txn.requester
        /\ msgs' = msgs \ {m}
    /\ dir' = IF txn.kind = "Read"
              THEN [mode |-> "Shared", holders |-> dir.holders \cup {txn.requester}]
              ELSE [mode |-> "Exclusive", holders |-> {txn.requester}]
    /\ txn' = Idle
    /\ UNCHANGED <<perm, copy, waiting, latest>>

-----------------------------------------------------------------------------
(* Nodes answering the home node *)

\* Hand the data to a reader and keep a read-only copy.
HandleFetch(n) ==
    /\ Msg("Fetch", n, 0) \in msgs
    /\ perm' = [perm EXCEPT ![n] = "Shared"]
    /\ msgs' = (msgs \ {Msg("Fetch", n, 0)}) \cup {Msg("Ack", n, copy[n])}
    /\ UNCHANGED <<copy, waiting, dir, txn, latest>>

\* Give the page up for a writer, returning the data.
HandleInvalidate(n) ==
    /\ Msg("Invalidate", n, 0) \in msgs
    /\ perm' = [perm EXCEPT ![n] = "Invalid"]
    /\ msgs' = (msgs \ {Msg("Invalidate", n, 0)}) \cup {Msg("Ack", n, copy[n])}
    /\ UNCHANGED <<copy, waiting, dir, txn, latest>>

\* Install the granted access.  A node that still holds a copy keeps it;
\* otherwise it takes the data from the grant.
ReceiveGrant(n) ==
    /\ \E m \in msgs :
        /\ m.type = "Grant"
        /\ m.node = n
        /\ copy' = [copy EXCEPT ![n] = IF perm[n] = "Invalid" THEN m.version ELSE @]
        /\ msgs' = (msgs \ {m}) \cup {Msg("GrantAck", n, 0)}
    /\ perm' = [perm EXCEPT ![n] = IF waiting[n] = "Read" THEN "Shared" ELSE "Exclusive"]
    /\ waiting' = [waiting EXCEPT ![n] = "None"]
    /\ UNCHANGED <<dir, txn, latest>>

-----------------------------------------------------------------------------

Next ==
    \/ \E n \in Nodes :
        \/ RequestRead(n)
        \/ RequestWrite(n)
        \/ Write(n)
        \/ HomeStart(n)
        \/ HandleFetch(n)
        \/ HandleInvalidate(n)
        \/ ReceiveGrant(n)
    \/ HomeAck
    \/ HomeGrant
    \/ HomeFinish

Spec == Init /\ [][Next]_vars

\* The home node must pick every pending request eventually.  HomeStart(n)
\* is disabled while another request is being served, so weak fairness is
\* not enough: the implementation needs a fair queue.
Fairness ==
    /\ \A n \in Nodes :
        /\ SF_vars(HomeStart(n))
        /\ WF_vars(HandleFetch(n))
        /\ WF_vars(HandleInvalidate(n))
        /\ WF_vars(ReceiveGrant(n))
    /\ WF_vars(HomeAck)
    /\ WF_vars(HomeGrant)
    /\ WF_vars(HomeFinish)

FairSpec == Spec /\ Fairness

-----------------------------------------------------------------------------
(* Properties *)

\* No stale reads: every copy a guest can read is the latest version.
Coherence == \A n \in Nodes : perm[n] # "Invalid" => copy[n] = latest

\* A writer is alone: no other node can read or write the page.
SingleWriter ==
    \A n \in Nodes :
        perm[n] = "Exclusive" => \A m \in Nodes \ {n} : perm[m] = "Invalid"

\* Between requests the directory matches reality, and the page is held
\* by at least one node.
DirectoryAccurate ==
    txn.kind = "Idle" =>
        /\ dir.holders # {}
        /\ dir.holders = {n \in Nodes : perm[n] # "Invalid"}
        /\ dir.mode = "Exclusive" <=> \E n \in Nodes : perm[n] = "Exclusive"

\* Every request is eventually granted.
RequestsServed == \A n \in Nodes : (waiting[n] # "None") ~> (waiting[n] = "None")

=============================================================================
