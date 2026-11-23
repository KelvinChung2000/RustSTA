# Annotated arc delays

A caller that computes the delays of some arcs itself, such as a place-and-route tool that reads
them from a device database and from its routing, supplies them as annotated arc delays: the
in-memory form of the `IOPATH` (cell arc) and `INTERCONNECT` (net arc) delays of SDF back-annotation
[@ieee1497_2001]. Every arc without an annotation keeps the delay of its library and wire model.

**STA-REQ-0900** Annotation input. The annotations of one corner are a set of entries, each keyed by
the two end nodes `(from, to)` of the arcs it annotates and holding one delay in ns per input
transition, output transition and analysis bound: `d[tr_in][tr_out][an]`. A single early/late pair
may stand for all four transitions. Every value is finite; a non-finite value is the error `T0090`
when the entry is made. An arc without an entry keeps its library and wire model delay.

**STA-REQ-0901** Resolution against the timing graph. An entry applies to every propagation arc
from `from` to `to`: net arcs, cell arcs (combinational, three-state and latch `D -> Q`, STA-REQ-0100)
and the clock-to-output launch arcs of sequential cells (STA-REQ-0217). An entry whose nodes are
not nodes of the graph, or between which no such arc exists (a timing check, two unrelated pins), is
the error `T0091`, which counts the entries and names the first ones in key order; it is never
ignored. Annotations of a corner that the analysis does not analyze are the error `T0092`. An entry
on an arc that is disabled (STA-REQ-0156, STA-REQ-0164, STA-REQ-0102) is accepted and, like the arc,
carries no arrival.

**STA-REQ-0902** Delay replacement. In every `(tr_in, tr_out, an)` that an annotated arc evaluates
(the transitions that its timing sense allows, from a present source transition, STA-REQ-0109),
its delay is the annotated value instead of the library or wire model delay. The replacement holds
wherever the engine reads the arc's delay: the forward propagation, the required times, the
propagated clock network (STA-REQ-0711) and the launch start rows of sequential outputs.
Annotated values are the delays of the corner before derating: the global early or late factor of
`set_timing_derate` multiplies an annotated delay exactly as it multiplies a computed one.

**STA-REQ-0903** Transitions. SDF carries delays only [@ieee1497_2001]. The output transition of an
annotated arc is the one its library and wire model compute at its input transition and load, so
annotations change no pin transition, no design-rule transition check and no timing check
constraint lookup.

**STA-REQ-0904** Unannotated arcs. A corner with annotations evaluates its arcs on the prepared arc
values of the propagation (STA-REQ-0723), as a corner with derates does. The delay and transition
of every unannotated arc, and the arrival of every pin that no annotated arc reaches, equal bit for
bit those of the same corner without annotations.

**STA-REQ-0905** Node identity. The analysis takes the annotations of each corner keyed by
`NodeId`, which is stable only for the frozen netlist it was computed from. A timing session keys
them by `SessionNodeKey` (a port bit or a generational pin id, STA-REQ-0452), which stays stable
across edits, and resolves them against the current netlist before every analysis. A key that names
no node of the edited netlist is the error `T0093`; the previous analysis stays.

**STA-REQ-0906** Session update. `TimingSession::set_delay_annotations` replaces the annotations of
one corner (an empty set removes them) and re-times the session. With annotations present, the
incremental analysis equals the full analysis of the same netlist and annotations bit for bit
(STA-REQ-0601, STA-REQ-0455).
