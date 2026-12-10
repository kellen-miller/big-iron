---------------------------- MODULE MCPlacement ----------------------------
(***************************************************************************)
(* Model-checking wrapper for Placement.  Definitions that exist only to   *)
(* make TLC runs smaller live here, not in the specification.              *)
(***************************************************************************)
EXTENDS Placement, TLC

\* Apps are interchangeable.  Machines are interchangeable only among the
\* initial voters and among the rest, because Init tells the two apart.
\* Symmetry reduction is unsound for liveness, so only the safety models
\* use it.
Symmetry ==
    {p @@ q @@ r : p \in Permutations(Apps),
                   q \in Permutations(InitialVoters),
                   r \in Permutations(Machines \ InitialVoters)}

=============================================================================
