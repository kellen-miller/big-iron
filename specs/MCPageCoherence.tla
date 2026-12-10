-------------------------- MODULE MCPageCoherence --------------------------
(***************************************************************************)
(* Model-checking wrapper for PageCoherence.  Definitions that exist only  *)
(* to make TLC runs smaller live here, not in the specification.           *)
(***************************************************************************)
EXTENDS PageCoherence, TLC

\* Nodes other than the home node are interchangeable.  Symmetry reduction
\* is unsound for liveness, so only the safety model uses it.
NonHomeSymmetry == Permutations(Nodes \ {Home})

=============================================================================
