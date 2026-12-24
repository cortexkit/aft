# Health freshness and unknown values

Health `metrics` includes `stale`, `stale_reason`, `generated_at_ms`, and `age_ms`.
`generated_at_ms` is the last successful census's monotonic milliseconds since the
health cache started, **not a Unix timestamp**. `age_ms` is the current cache time
minus that timestamp; `snapshot_age_ms` is an alias retained for existing clients.
A successful census sets `stale: false` and `stale_reason: null` (even if an
individual root reports busy or degraded).

When the executor scheduler cannot be snapshotted without contention, health retains
the last measured census and its original timestamp, sets `stale: true` and
`stale_reason: "executor_contended"`, keeps increasing the age across repeated
failed refreshes, and preserves the detail `executor scheduler state could not be
snapshotted without contention`. One missed refresh does not by itself make health
Degraded. While the retained census is younger than three ordinary health-rollup
intervals, its existing contention detail accompanies an Ok status. Health becomes
Degraded when no census has succeeded for three intervals: currently 90 seconds,
because the ordinary interval is 30 seconds. The one-second contention retries do
not change this wall-clock threshold. Before any successful census, the existing
unknown-census Degraded report still applies; timestamp and ages are null, as are
unmeasured actor/root counts, root rows, call-graph counters, LSP/lifecycle data,
memory totals, and embedding availability. Null means **unknown**, not zero, empty,
or available. The initial pending census uses `not_yet_sampled`; a nonblocking
cache-read miss uses `cache_contended`.

Root actor snapshots use the same three-interval grace period independently per
root, measured from that root's last successful snapshot. Repeated misses do not
reset the timer, and a successful root snapshot or root removal clears it. A root
first observed as contended gets the same grace period from that observation. The
root contention detail remains visible during the grace period, but only a root
whose last successful snapshot is at least three intervals old contributes to a
Degraded verdict. These root snapshots can still come from a successful overall
census, so `stale` remains false and `stale_reason` remains null.

Fresh probe signals (dispatch liveness, dispatch-path/runtime counters other than
the census-derived LSP counts, process I/O, indexing progress, and write-ledger
counters) remain independent of census freshness.

A reader of stale census data should skip verdicts that rest on it and wait for a
fresh one before calling a problem recovered. Unknown roots are not an empty
census.

The 12 KiB health metrics budget allocates process telemetry first. Individual
project rows and grouped summaries together receive at most 6 KiB and only the
space left after process telemetry. `root_count`, not `roots.length`, is the fleet
size. `roots` retains exceptional identities, ordered by severity; repeated normal
states (including a progressing call-graph rebuild) appear in `root_groups` with
the state/component-status tuple, `count`, up to three `examples`, and an exact
`examples_omitted` count. Failed or stalled rebuilds remain individual diagnostics.
`root_details_omitted` counts all roots not individually listed;
`root_detail_gap.summarized` identifies how many were grouped. Budget cuts to
groups also report `root_groups_omitted` and `root_group_roots_omitted`.

A grouped or omitted root is not evidence that a previous problem of that root
recovered. Group examples are not an inventory or a substitute for a root-local
probe.
