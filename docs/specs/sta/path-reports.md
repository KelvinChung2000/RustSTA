# Path reports of the propagated analysis

A timing report lists the worst paths of a design with the delay of every arc on them. A
place-and-route tool that annotates its own arc delays (STA-REQ-0900) or analyzes under global
derates (STA-REQ-0902) reads these reports to find what limits each clock domain pair. A report
is only useful when its numbers are those of the analysis that the slacks and the arc timing
(STA-REQ-0912) come from. This page specifies that agreement and the session query that returns
the worst paths of the current analysis.

**STA-REQ-0918** Arc delays of a reported path. Each arc step of a reported path carries the delay
that the forward propagation of the same analysis used for that arc, its input and output
transition and the bound: the prepared arc value where the lowered problem has prepared arc values
(the annotated delay or the library and wire model delay, times the global derate of the bound,
STA-REQ-0902), else the wire record of the arc, else the cell delay table at the propagated source
transition and the destination load. One delay reader serves the forward path trace, the
required-time propagation and the arc timing query, so that the three cannot read different
delays. This holds for the ranked path table (`PathTable`, STA-REQ-0215) and for the session query
of STA-REQ-0920. A clock-to-output launch is not a propagation arc (STA-REQ-0912): its delay is
the start-row arrival at the output minus the clock arrival at the clock pin, which equals the
annotated or library launch delay times the derate bit for bit when the clock arrival is zero.

**STA-REQ-0919** Arrivals and slack of a reported path. Each pin of a reported path carries the
propagated arrival of its node, tag, transition and bound, and the first pin carries the arrival
of its start row; a path table does not recompute the arrival of a launch from the library. Each
arc step also carries its entry time: the arrival at the source of the arc, or, for an arc with a
tag map (latch `D -> Q` arcs, STA-REQ-0221, and the tag changes of timing exceptions), that
arrival after the map's shift and window clamp, as the propagation evaluates the map. On the f64
CPU backend, the arrival at the sink of a step equals its entry time plus its delay bit for bit.
The arrival, required time and slack of a path are those of its check record (STA-REQ-0218 to
STA-REQ-0224), including multicycle paths (STA-REQ-0271) and latch time borrowing, and the arrival
at its last pin is the record's arrival. Two equalities follow. The slack of the first path of a
domain pair equals the arc slack of that pair (STA-REQ-0914) on every arc of the path that follows
its last clamped tag map step, since the arc slack subtracts the shift of a map without its clamp.
The slack of a path whose record has the smallest slack of the bound at its endpoint over all
domain pairs equals the endpoint's pin slack (STA-REQ-0227). Both hold up to the rounding of the
forward sums against the backward differences, and bit for bit when every sum is exact.

**STA-REQ-0920** Session query. `TimingSession::worst_paths(corner, bound, n)` returns, for each
domain pair `(launch clock, capture clock)` of the corner's check records of the bound's family
(the setup family for the late bound, the hold family for the early bound), in `(launch, capture)`
order, the `n` worst paths of that pair: at most one per endpoint, the one of the record with the
smallest slack, ordered by increasing slack, with ties broken by endpoint node, data transition and
tag. The query reads the current state of the session, so after an edit, `set_delay_annotations`
or `merge_delay_annotations` it reports the new delays. A corner that the session does not
analyze is the error `T0095`, as for the arc timing query (STA-REQ-0917).

**STA-REQ-0921** Path structure. A path of STA-REQ-0920 is traced backward from its check record
over the predecessors of the propagation (STA-REQ-0400). A predecessor names a source node and
transition; the arc and the source tag of the step are the incoming arc and, for an arc with a tag
map, the map record from that source whose propagated value is closest to the sink's arrival, the
first in the propagation's evaluation order on a tie. The path starts at a pin without a
predecessor. Its start is a launch when that pin is the output of an enabled clock-to-output launch
that seeds the start tag: a clock edge that reaches its clock pin starts that tag there
(STA-REQ-0217, the tag of a `-from` exception state included). It is a seed otherwise (an input
delay or a clock source). Several such launches from one clock pin with one clock arrival, such as
state-dependent arcs, are one launch whose delay is that of the start row. Launches from two clock
pins, or with two clock arrivals, into the same output are ambiguous and the error `T0096`.
Every pin carries its node, session node key (STA-REQ-0905), tag and transition, and every step
its graph arc index and the shift of its tag map record (`0` for an arc without a tag map).
