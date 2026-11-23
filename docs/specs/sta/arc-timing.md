# Arc slack and criticality

A timing-driven placer or router weights each source-to-sink connection by how close it is to
the critical path. PathFinder blends the delay and the congestion cost of each connection by such a
weight [@mcmurchie1995pathfinder]; the timing-driven placer of [@marquardt2000timing] defines the
slack of a connection `(i, j)` as `T_required(j) - T_arrival(i) - delay(i, j)` and its criticality as
`1 - slack / D_max`, for circuits with one clock. This page specifies that query for constrained
designs with several clocks, over every propagation arc of the timing graph.

**STA-REQ-0912** Arc set and identity. The query returns one row per propagation arc of the timing
graph (`TimingGraph::arcs`: net arcs and cell arcs, STA-REQ-0100), in arc index order, so that row
`i` is arc `i`. A row names the arc by its two end nodes `(from, to)` as `NodeId` and as
`SessionNodeKey` (STA-REQ-0905), and gives its `ArcKind`. Two cell arcs between the same pins are
two rows. The clock-to-output launch arcs of sequential cells (STA-REQ-0217) are not propagation
arcs: their delay enters the start rows of the outputs, and they have no row. Net arcs of the clock
network are rows like any other.

**STA-REQ-0913** Arc states. Each row has exactly one of these states:
`Disabled(reason)` for an arc that the graph disables (STA-REQ-0102, STA-REQ-0156, STA-REQ-0164),
with its `DisableReason`; `NoArrival` for an enabled arc that no arrival passes in either analysis
bound (its source has no arrival of any tag, or a latch arc whose window admits none); otherwise
`Propagated`, with a setup and a hold result that are each either a slack or `Unconstrained`. An
arc is unconstrained in a bound when no tag that it propagates has a required time of that bound
at its sink. A false path removes checks and no arrival (STA-REQ-0259), so the arcs that only false
paths pass are `Propagated` and `Unconstrained`, not `NoArrival`. No state is a NaN or a sentinel.

**STA-REQ-0914** Domain pairs and arc slack. A domain pair `p = (l, c)` is a launch clock and a
capture clock of a check record of the corner. The required times `R_p` are those of STA-REQ-0227
with only the records of `p` seeded. For an arc `u -> v` with delay `d(tr_in, tr_out, an)`, the
setup slack in `p` is the minimum, over every transfer of a tag `t` at `u` to a tag `t'` at `v`
(`t' = t` on an arc without tag map; each record of a latch `D -> Q` tag map whose window admits
the arrival, with its `shift`, as the required times propagate it), every transition pair the arc
evaluates with a present source transition, and a present arrival `A(u, t, tr_in)` with a finite
`R_p(v, t', tr_out)`, of `(R_p(v, t', tr_out) - d - shift) - A(u, t, tr_in)` in the late bound.
The hold slack is `A(u, t, tr_in) - (R_p(v, t', tr_out) - d - shift)` in the early bound. The setup
and hold slack of the arc are the minimum over all pairs. Bit for bit, this equals the same
expression with the required times of all records, so at a pin that is not an endpoint the worst
pin slack of STA-REQ-0227 equals the minimum arc slack over the arcs that leave it.

**STA-REQ-0915** Normalising time. The normalising time `D_req(p)` of a domain pair is the largest
required time over the setup-family check records of `p` (setup, recovery, latch setup, output
maximum and clock-gating setup checks). A check record holds its required time relative to the
nominal time of its launch edge, so `D_req(p)` is the largest time budget that a path of `p` has
from its launch. With one clock and every sink required at the critical path delay `D_max`, as in
[@marquardt2000timing], `D_req = D_max` and the criticality below is theirs. A multicycle path or
maximum delay of `p` moves its record's required time and so `D_req(p)`. A domain pair with only
hold-family records has no `D_req` and no setup slack.

**STA-REQ-0916** Criticality. The criticality of an arc in a domain pair `p` with setup slack `s` is
`1 - s / D_req(p)`, clamped to `[0, 1]`. When `D_req(p) <= 0`, no path of `p` meets its check even
at zero delay, and the criticality is `1`. The criticality of an arc is the maximum over the pairs
in which it has a setup slack; an arc without a setup slack has none. The query also returns the
domain pairs with their `D_req`, and the setup slack and criticality of each arc in each pair. The
hold slack has no criticality.

**STA-REQ-0917** Session query. `TimingSession::arc_timing` returns the rows of one corner in bulk;
a corner that the session does not analyze is the error `T0095`. The query reads the current state
of the session, so after an edit, `set_delay_annotations` or `merge_delay_annotations` it returns
the timing of the new delays. Its result equals bit for bit that of the same query over a full
analysis of the same netlist and annotations, which `verify_against_full` checks
(STA-REQ-0455, STA-REQ-0906, STA-REQ-0907).
