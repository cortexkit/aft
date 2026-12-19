# Nightly OSS cost gate

`cost-gate.sh` runs the standalone `oss-matrix.sh` harness twice over a fixed,
shallow-cloned corpus and compares the better (lower) observation for each
metric with the baseline for that machine: `cost-baselines.mac-mini.json` for
the nightly Mac mini, or [`cost-baselines.json`](cost-baselines.json) for the
manual GitHub-hosted Linux path. Running twice is
intentional: one slow scheduler interval is treated as noise and must not page
anyone.

## Isolated Mac mini nightly

The cost job runs at **03:05 UTC** on `[self-hosted, mac-mini]`. The runner
accepts one GitHub job at a time, so an already-running release build simply
delays the nightly. No release workflow or release-build storage is changed.
Linux cost measurements remain available only through manual dispatch with
`runner=linux`; their baseline is never compared with Mac numbers.

`mac-cost-gate.py` keeps Cargo output, the SHA-addressed pinned corpus and run
storage under **`~/aft-nightly-cost/`**, outside the Actions checkout and outside
the disposable macOS Caches folder. It creates `.metadata_never_index`, applies
the runner user's `tmutil addexclusion`, and verifies the exclusion. A missing
tool, disk or permission is an operator problem: the workflow installs only the
pinned Rust toolchain into the runner user's home (as the release jobs do) and
never installs system software or uses sudo. The binary is rebuilt and any changed corpus
pins fetched before measuring. Measurement uses
`--prepared-only`, which refuses to build, fetch or generate missing inputs.

The nightly check may start between **02:00 and 05:00 UTC**; a start outside
that range records **not run: outside 02:00–05:00 UTC start window**. It
measures only in the fixed **03:00–05:00 UTC** isolation window and asks MOTOR
for the hold at 03:00, not after a long build. A start before 03:00 prepares
first, waits for 03:00 if preparation finished early, then requests the hold
(right after preparation if that ran past 03:00). A start at or after 03:00
requests the hold first and prepares while it is pending. While a hold is
pending, MOTOR admits a new fleet job only if that job's time limit ends at
least 30 minutes before the hold expires, so a hold pending from 03:00 keeps
long jobs off the Mac mini for the whole window. Every exit before measuring
(failure, too late, interruption) removes the run's own hold. It writes
`/Users/Shared/motor-macos-hold/hold.json` with a per-run owner
`aft-nightly-<GitHub run id>` (lowercase letters, digits and hyphens, at most 64
characters) and an RFC 3339 UTC expiry of 05:00. The record contains exactly
`owner` and `expires_at`, is a regular file of at most 4 KiB, and is published
by writing a temporary file in the same folder and renaming it. UTC expiry
accepts `Z` or `+00:00`. The check then waits for **the same owner and expiry** in
`/Users/Shared/motor-macos-grant/granted.json`, validating the same record format.
Per-run owners reject a prior run's grant while MOTOR is still removing it.
A process listing is never the
start decision. Draining can take about 45 minutes; the check waits for a grant
until the window ends. No grant records **not run: machine busy**, without
failing the night. A start with less than the expected measurement duration
plus ten minutes remaining, at the start, when the hold is due, or after the
grant, records **not run: too late in the window**. The initial expected
duration is 30 minutes; subsequent
runs use the longest of the last three successful measured durations.

During capture and independent verification, a one-second monitor records job
VM processes (including MOTOR's `com.apple.Virtualization.VirtualMachine`),
swap growth, grant loss/change and window expiry. Any of these makes the night
**not judged**, even if the comparator failed; no candidate is accepted. The
whole measurement process group is stopped at 05:00. The hold is removed in a
`finally` block and an always-run Actions step also removes it on cancellation.
MOTOR owns removal of the grant file.

Every run carries model, CPU/core count, memory, macOS version, power source
and power settings in `machine.json`, with a post-run snapshot and a separate
`night-status.json` verdict. Pass logs also record model, CPU, macOS and power.
Artifacts retain those records, CSVs, logs and any accepted candidate, not the
index payloads. The retained local index scratch is removed after measurement.

### Mac memory and baseline capture

`peak_rss_mb` on macOS is the direct AFT child's **`wait4` `ru_maxrss`**, converted
from Darwin bytes to MiB. It is the process's peak resident memory over its
lifetime, closest to Linux `VmHWM`. Physical footprint is not used: its charge
accounting includes non-resident memory and is not peak RSS. Both Popen reap
paths retain the child's usage, so an early `poll()` cannot discard it.
`peak_rss_source=darwin-wait4-ru_maxrss-bytes` and
`peak_rss_ru_maxrss_mb` name the source honestly; the Linux-only
`peak_rss_hwm_mb` is `n/a` on Mac. Missing usage is a measurement gap, never a
sampled fallback or zero. CPU comes from that same child's fractional user and
system seconds. The existing budgets and every Linux assertion remain intact.
Phase-by-phase kernel high-water attribution remains Linux-only.

Bootstrap the Mac baseline with two **separate** workflow runs on the same task
branch, after MOTOR enables grants, each within the isolation window:

```bash
gh workflow run cost-gate.yml --ref <task-branch> \
  -f runner=mac-mini -f repo=all -f write_baseline=true
```

Each run requires two ready capture passes within the existing tolerance/floor
rule, then gates two independent fresh-storage verification passes. The first
Mac capture uses only the Linux file's pins and budgets, never its measured
values. Candidates are uploaded as `cost-baselines.candidate.json`, not committed
by CI. Review the two dispatches side by side, require their per-metric minima
to agree under the same spread rule, and commit the accepted candidate as
`cost-baselines.mac-mini.json`. Keep the Linux file unchanged.

Pure contract checks (including stand-in hold/grant folders, no real MOTOR state):

```bash
python3 -m unittest discover -s scripts/telemetry -p 'test_cpu_precision.py' -v
python3 -m unittest discover -s scripts/telemetry -p 'test_mac_cost_gate.py' -v
```

## Mac mini holds for CI

The Tests jobs and both macOS release builds need the fleet VM scheduler
(MOTOR) to honour holds at all hours (`hold_window = "always"`). After checkout,
each job requests a hold and waits for a grant with the same owner and expiry.
At the first grant, it renews the hold once for three hours and waits for MOTOR to
acknowledge the new expiry before work starts. The renewal wait stops after
five minutes or at the original 50-minute deadline, whichever is earlier.
Owners use `aft-tests-<run id>-<attempt>-<job>`, with the shard number
appended when a matrix shares a job ID. An `always()` step removes only that
job's hold, even after failure; MOTOR owns the grant file.

The release jobs have a 200-minute total timeout. Each puts all build and
packaging steps in a composite step with a separate 150-minute timeout, so a
quick grant cannot leave them running past the renewed lease.

## Run locally

Build the same release-profile binary used by the scheduled workflow, then run
the comparator:

```bash
cargo build --release -p agent-file-tools
scripts/telemetry/cost-gate.sh
```

The fixed corpus is four public repositories plus a deterministic, non-Git
24,000-file tree with one Rust probe file (the remaining files exercise
file-count and search traversal without making the synthetic callgraph a fake
large application):

| Name | Shape | Pinned source |
| --- | ---: | --- |
| `redox` | Rust OS, about 3.8k files | `redox-os/redox` (SHA in the baseline) |
| `typescript-eslint` | TypeScript monorepo, about 7.5k files | `typescript-eslint/typescript-eslint` (SHA in the baseline) |
| `jupyterlab` | Python, about 3k files | `jupyterlab/jupyterlab` (SHA in the baseline) |
| `hugo` | Go, about 2.5k files | `gohugoio/hugo` (SHA in the baseline) |
| `synthetic-24k` | non-Git, exactly 24,000 files | generated by `synthetic-v2` |

Repositories are cached under `${AFT_COST_GATE_CACHE_DIR:-~/.cache/aft-cost-gate}`
and each checkout is fetched at depth one at the exact SHA recorded in the
baseline. Results, runner logs, and per-repository AFT logs go under
`${AFT_COST_GATE_RESULTS_DIR:-$TMPDIR/aft-cost-gate-results}`. Use `--repo` to
run one fixed repository, for example:

```bash
scripts/telemetry/cost-gate.sh --repo redox --budget-min 15
```

The comparator self-test uses synthetic CSV and baseline files and exercises
pass/fail decisions for every core metric, including the absolute-floor rule
and the two-state reporting described below:

```bash
scripts/telemetry/cost-gate.sh --self-test
```

The harness's phase attribution has its own check, which needs no corpus, no
binary and no `/proc`:

```bash
scripts/telemetry/oss-matrix.sh --self-test-phases
```

## A baseline belongs to the machine that measured it

Peak RSS, CPU seconds and wall time are properties of the machine as much as of
the code. The baseline therefore records `measured_on.platform`, and the gate
refuses to compare against a baseline captured elsewhere (exit 2, distinct from
a regression's exit 1) rather than reporting the difference between two
machines as a code change.

This is not hypothetical. The first committed baseline was a local capture on
the development machine, and the gate measures on github-hosted `ubuntu-24.04`.
On the same pinned `hugo` revision the capture machine needed 68,433 ms to
build the callgraph and CI needs about 38,700, while CI's peak RSS runs roughly
24% higher. Every one of the first seventeen scheduled runs failed, and the
first of them was already over limit on the night the gate landed: nothing had
regressed, the two numbers were answers to different questions.

A local run is still useful for triage. Pass `--ignore-platform` and it will
measure and print, but it will not gate, because it cannot.

## What is measured

The current profile is `index-store-no-inspect-post-edit-refresh-v5`, introduced for the
repository-wide index store in AFT 0.64. The older store's trigram build,
SQLite callgraph resolution, and ready-to-first-query lifecycle events no
longer exist on the production path. Their measurements are retired, not
filled with zero or inferred from unrelated log messages. Historical CSV
reading remains available for diagnosis, but those columns cannot be blessed
into the new baseline.

- `index_store_build_ready_ms` measures configure to the text plane becoming
  ready; `callgraph_store_build_ready_ms` measures configure to the call graph becoming
  ready. The harness uses a monotonic clock and polls the structured status
  surface every 50 ms. Both require `data_store` in status. These are externally
  observed readiness times, including binding/configuration and up to one poll
  of observation error, not the removed stores' internal build durations.
- `search_first_query_latency_ms` and `callgraph_first_query_latency_ms` measure
  monotonic request/response latency for the first grep and callers probes after
  readiness. Grep must return the known literal, and the graph probe must return
  the known original call edge. These
  are not the retired `*_first_query_ms` metrics, which measured the gap between
  readiness and the first query, including harness polling and intentional waits.
  Their new names prevent that gap from being mistaken for query latency; the
  existing 25% tolerance and 3,000 ms floor carry forward, not the old values.
- `callgraph_refresh_ms` measures **after the edit reply returns** until exact
  call-graph reads verify the new edge is present and the old edge is absent.
  It excludes the edit tool's backup, durable write and response time, recorded
  separately as diagnostic `edit_apply_ms`. Before configure, the harness creates
  an isolated Rust probe with two targets and one caller, then edits the call
  from the first target to the second. The probe is
  removed after AFT exits; pinned source files are never edited. Each corpus
  therefore contains its pinned files plus this same small probe during capture.
  Profile v4 timed the edit and graph catch-up together; its values are not
  compatible with this post-edit definition. No warm-up edit is performed.
- Diagnostic `edit_backup_ms` / `edit_write_ms` and their `*_phases` CSV columns
  retain the probe's slow-edit log durations and phase breakdowns where emitted.
  Missing slow-edit records are `n/a`, not zero. These and `edit_apply_ms` never
  become baseline budgets. CPU and kernel peak still cover the entire process,
  including edit work.
- On Linux, `peak_rss_mb` uses the kernel's `VmHWM` for the same AFT process
  sampled by `ps` and `/proc/<pid>/stat`. A final read before AFT shuts down is
  required; a missing kernel peak is missing data, never zero or a fallback to
  the polled value. `peak_rss_sampled_mb` retains the two-second sampled maximum
  as a diagnostic. The 20% tolerance and 128 MB floor are unchanged.
- This fixes sampling aliasing exposed by the first new-store capture
  (workflow run 43083077307). Jupyterlab's graph-build peak moved from about
  6.0 seconds to 5.5 seconds between passes. Two-second polling caught the first
  spike but missed the second: 292.4/227.1 MB looked 29% apart. The kernel
  recorded 292.4/289.8 MB, only 0.9% apart, while both passes built the full
  graph and verified the refresh. The failed capture is not blessed or
  relabelled; this profile requires a fresh capture.
- `waiting_on.<cause>` counts structured slow tool calls (over two seconds)
  attributed to build, limiter, artifact-load or resolver waits. Its budgets
  limit call counts, not milliseconds; zero observed calls is a real zero.
- Semantic and inspect remain disabled. Every pass has fresh storage. CPU,
  waiting-on budgets, pinned corpus revisions, two-pass per-metric minimum
  selection and the comparator's limit formula are unchanged. Memory phase
  labels now describe externally observed
  building/ready/refresh phases rather than obsolete internal stages.
- Readiness retains the 25% tolerance and 3,000 ms floor. Refresh inherits the
  former resolution budget's 20% tolerance and 500 ms floor. Resource and
  waiting-on thresholds are preserved verbatim by the baseline writer.
- Baseline generation requires two ready passes with every core metric and
  refuses a pair whose maximum exceeds the minimum's tolerance/floor budget.
  A noisy capture is a failed capture, not permission to widen a threshold.
- A baseline from the retired profile is incompatible. A fresh capture on the
  gate's hardware with `write_baseline: true` is required; no old timing or
  sampled-memory number is relabelled. That dispatch also gates two independent
  fresh-storage passes in the same job against the new candidate, with logs/CSVs
  under `verification/`. The baseline candidate is uploaded for review, not
  automatically committed. Offline blessing must select the capture's two CSVs,
  not a directory containing both the capture and verification passes.

The pure probe controls run without a corpus or AFT binary:

```bash
scripts/telemetry/oss-matrix.sh --self-test-store
```

The following describes the **retired profile**, retained to explain historical
nightly results and the investigations below. It is not the current capture
contract. No human-readable log message is a gate input in either profile.

- The measurement profile is `cold-index-no-inspect-v1`: trigram and callgraph
  build together with semantic and inspect disabled. Inspect's opportunistic
  refresh after callgraph readiness is not a cold-index cost. Previously that
  refresh raced the first-query probes and process shutdown, so the same Hugo
  binary could measure roughly 190 or 300 MB depending on how much inspect work
  ran before the final sample. Disabling inspect leaves index concurrency,
  allocator policy, sampling cadence, tolerances, and the two-run rule unchanged.
  Inspect performance needs its own workload rather than an accidental fraction
  of a refresh inside this one.
- Each CSV row and blessed repository records `measurement_profile`. The gate
  refuses a missing or different profile (exit 2), including with
  `--ignore-platform`, instead of comparing different workloads. Existing
  inspect-inclusive baselines must be re-recorded on the CI runner using
  `write_baseline: true`; do not just tag their old numbers with the new profile.
  Offline blessing requires the profile in every source CSV row. A one-repository
  capture migrates only that repository; the others still need re-recording.
- Search and callgraph cold `build_ready` elapsed time, first-query latency,
  and the callgraph resolution stage's duration (`callgraph_resolution_ms`)
  come from `index_event` records. The resolution stage's share of the build is
  printed on the `OBSERVED` line marked `(ungated)`; see
  [resolution is gated on its duration](#resolution-is-gated-on-its-duration).
- Peak RSS and CPU seconds come from the runner's process sampler.
- `waiting_on.<cause>` is the breakdown emitted in the runner CSV from
  structured `slow tool_call` records whose total is greater than two seconds.
  Slow calls the plugins make in the background (completion drains, task
  status polls and the rest of the native plumbing allowlist) are logged at
  debug level, so at the default level these records cover agent tool calls
  only.
- A regression prints the metric, baseline, observed minimum, allowed limit, and
  the three largest numeric `index_event` deltas for the selected observation.
- Every repository also prints an `OBSERVED` line with both runs' values for
  every metric, on every run, whether or not it is about to fail. Printing values
  only beside a regression censors the record exactly where a noise question
  needs it, because the runs that passed are the runs whose numbers are missing.
  The run additionally prints the core count and total memory it measured on,
  since peak RSS and CPU seconds depend on both and the job log names only the
  runner image.
- A `PHASES` line beside it says where each run's high-water mark was taken.
  The runner samples `VmHWM` and `VmRSS` four times a second and labels every
  sample with what each plane was doing — the callgraph stage, the search
  (trigram) build, and any Tier-2 inspect category — so each step of the mark
  is charged to the phase that took it. Two builds overlapping is a shape peak
  RSS alone cannot show, and it is what a peak with two states turned out to
  be. Labels come from the timestamps the process wrote rather than from when
  the harness read them, because the log is buffered and a quiet stretch
  delivers everything at once. The full per-run trace is written beside each
  repository's AFT log as `phase-memory.csv`.
- A `BIMODAL` line appears for any metric recorded as having two separated
  states, saying which one the run landed in. See
  [the row no longer flaps](#the-row-no-longer-flaps).

The committed tolerance is per metric. Timing uses a 3,000 ms floor because
process startup and the first scheduler poll dominate tiny runs.
The effective upper limit is
`max(baseline * (1 + tolerance_pct), absolute_floor)`, which keeps tiny timing
and resource values from flapping. All metrics are lower-is-better.

A metric can also be recorded without being compared, by setting `gated: false`
and an `ungated_reason` beside it. The gate refuses a baseline that excludes a
metric without writing down why. No metric is ungated at present.

### Resolution is gated on its duration

The gate used to compare `callgraph_resolution_share_pct`, the resolution
stage's share of the callgraph build. A share rises when resolution slows down
and rises just as much when the stages around it speed up, so it cannot tell a
regression from an improvement. It proved that on 2026-09-24: cold-build
extraction stopped doing quadratic per-file cleanup, and the gate failed
`typescript-eslint`, `jupyterlab` and `hugo` for three nights running although
resolution itself had not moved. From the per-repository AFT logs in the
uploaded artifacts (run 1 / run 2, milliseconds):

| Repo | Night | Build | Extraction | Resolution | Share % |
| --- | --- | ---: | ---: | ---: | ---: |
| `redox` | 09-23 | 4355 / 4303 | 1712 / 1675 | 2344 / 2325 | 53.8 / 54.0 |
| `redox` | 09-26 | 4222 / 4128 | 1293 / 1241 | 2615 / 2578 | 61.9 / 62.5 |
| `typescript-eslint` | 09-23 | 49118 / 48481 | 29495 / 28830 | 18905 / 18943 | 38.5 / 39.1 |
| `typescript-eslint` | 09-26 | 32802 / 33069 | 12906 / 12840 | 19159 / 19480 | 58.4 / 58.9 |
| `jupyterlab` | 09-23 | 98930 / 99851 | 65041 / 65812 | 31954 / 32101 | 32.3 / 32.1 |
| `jupyterlab` | 09-26 | 53552 / 54001 | 19965 / 20303 | 31559 / 31725 | 58.9 / 58.7 |
| `hugo` | 09-23 | 38704 / 38733 | 22155 / 22189 | 15309 / 15306 | 39.6 / 39.5 |
| `hugo` | 09-26 | 25667 / 25485 | 8983 / 8872 | 15394 / 15354 | 60.0 / 60.2 |

So `callgraph_resolution_ms` is gated instead, with a 20% tolerance and a
500 ms floor. The floor is below the 3,000 ms of the other timings because the
interval is measured inside the process and carries no startup or first-poll
cost; it only keeps `synthetic-24k`'s 1 ms stage from paging on one tick,
which also retires the exclusion that metric needed as a share. The self-test
holds both directions with the numbers above: the 09-26 `hugo` runs pass, and a
resolution stage 27% slower with extraction unchanged fails on
`callgraph_resolution_ms` alone while the whole build, 11% slower, still fits
inside its own band.

Results written before the matrix had a `callgraph_resolution_ms` column are
read by multiplying the build time by the share, which is exact only when both
cells describe one build; with more than one build nothing is derived.

### Where the floor binds, and where the tolerance does

`peak_rss_mb` carries `absolute_floor: 128.0` for every repository, so the
effective limit is the tolerance only once the baseline passes 106.7 MB. That
splits the corpus in two:

| Repo | Baseline MB | 20% tolerance | Effective limit | Governed by |
| --- | ---: | ---: | ---: | --- |
| `redox` | 126.4 | 151.7 | 151.7 | tolerance |
| `synthetic-24k` | 59.2 | 71.0 | 128.0 | **floor (+116%)** |
| `hugo` | 420.0 | 504.0 | 504.0 | tolerance |
| `jupyterlab` | 596.3 | 715.6 | 715.6 | tolerance |
| `typescript-eslint` | 799.3 | 959.2 | 959.2 | tolerance |

The floor is deliberate for a small corpus: a process's fixed cost — binary,
runtime, allocator arenas, one thread stack per worker — is tens of megabytes
regardless of how little it indexes, so a 20% band around a small number is
mostly a band around that fixed cost, and it would flap. But it is worth being
explicit that where the floor binds it *replaces* the tolerance rather than
backing it up: `synthetic-24k` may more than double its peak RSS before the
gate says anything.

This mattered. Under the previous, development-machine baseline `redox` sat at
79.7 MB, so its limit was the 128 MB floor and not the 95.6 MB the tolerance
asked for — 60% of headroom that nobody chose. A real +35% step (see below)
landed inside that headroom, and `redox` then hovered a hair under 128 for
nights on end, crossing on 2026-09-15 at 128.1 and again on 2026-09-21 at
134.5. The crossing dates were noise around a threshold that had nothing to do
with the change. On the re-captured baseline `redox` is above the floor and its
limit is once again the tolerance it was given.

## What the seventeen red nights actually contained

Separating the broken instrument from the real movement leaves one measured
cause and one open item.

### The step: the TOML language lane, 2026-09-07

`git bisect` over the window between the 2026-09-04 capture and the 2026-09-20
nightly, building each candidate and measuring `redox` peak RSS with a fixed
harness, lands on `70a0d7e7a` ("mason: add TOML language lane", crate version
0.55.1). Local two-run minima on one machine, same corpus, same harness:

| Revision | Date | `redox` peak RSS MB |
| --- | --- | ---: |
| `84907c391` (the capture's own commit) | 2026-09-04 | 82.8 |
| `fcd9fb76b` (parent of the lane) | 2026-09-07 | 77.5 |
| `70a0d7e7a` (**the lane**) | 2026-09-07 | **104.8** |
| `40511e0f6` | 2026-09-07 | 104.3 |
| `28c05a80a` | 2026-09-08 | 103.4 |
| `696c238ef` | 2026-09-12 | 105.9 |
| `7a936156c` | 2026-09-20 | 105.5 |

The cause is not subtle once the corpus is looked at: **3,514 of `redox`'s
3,815 files are `.toml`**. Adding the lane made 92% of that repository
indexable for the first time. Holding the binary fixed at current `main` and
varying only the corpus:

| Corpus | Peak RSS MB | CPU s |
| --- | ---: | ---: |
| `redox` as pinned | 113.6 | 5.93 |
| the same tree with its `.toml` files removed | 72.1 | 2.39 |

So this is the deliberate price of indexing a language, charged in proportion
to how much of a repository that language covers. It is recorded rather than
fixed. Three properties are worth stating because they are what rules other
explanations out:

- **Not a static footprint.** One binary, two corpora, 41.5 MB apart. The cost
  is the work, not the grammar.
- **Not an accumulator.** The series above is flat for the thirteen days after
  the step. `synthetic-24k`, which holds one `.toml` among 24,000 files, sits
  between 59.2 and 60.0 MB on every one of the seventeen nights while having
  the longest search build in the matrix — a build-time accumulator would show
  there first.
- **Not the semantic plane.** The matrix configures `semantic_search: false`,
  so no measurement here touches the embed path.

The gate should have reported this on 2026-09-08 and did not, because it was
already failing for an unrelated reason. A gate that is always red cannot
report a regression; that is the whole cost of leaving a broken baseline in
place.

### The second step: `jupyterlab` peak RSS, and what it turned out to be

On 2026-09-21 `jupyterlab` moved from 596.3/598.0 MB to 719.8/753.2 MB with CPU
seconds going 119/120 to 137/138 and callgraph wall time up only 2.8%. Both
runs moved together, so it was never a single noisy sample. The previous entry
left it open because an A/B of the two nightly revisions built and measured
locally gave 540.5 → 556.1 MB, +2.9%: the effect did not reproduce off the
runner, and the next step it named was to bisect it on the runner.

Measured on the runner it reproduces exactly, and it is a code step rather than
noise or a change of machine. It is not a cost of the cold build: it is the
Tier-2 inspect plane running inside the measured process, sometimes on top of
the build and sometimes after it. [The mechanism](#the-mechanism-measured) is
below; the A/B that led there is kept because the numbers in it are still the
record of what the runner measured.

#### The A/B

`workflow_dispatch` on the two heads, with the comparator, the baseline and the
workflow held at their current versions in every case. `oss-matrix.py`, which
does the measuring, is byte-identical across the whole window, so the binary is
the only thing that varies. Every run below is github-hosted `ubuntu-24.04`,
image `20260907.300.1`, 4 cores, 15.6 GiB, and every dispatch ran on
2026-09-21 between 15:01 and 16:35 UTC.

| Head | Context | Peak RSS MB (run-1/run-2) | CPU s | callgraph ms |
| --- | --- | ---: | ---: | ---: |
| `7a936156c` | full matrix, nightly `35497655316` (09-20) | 596.3 / 598.0 | 119/120 | 96,667 |
| `7a936156c` | full matrix, dispatch `35622032508` | 606.1 / 599.3 | 130/129 | 106,834/106,546 |
| `8802cf0fb` | full matrix, nightly `35575393418` (09-21) | 719.8 / 753.2 | 137/138 | 99,290 |
| `947a55b59` (`main`) | full matrix, dispatch `35618067728` | 779.5 / 729.8 | 138/138 | 99,270/99,469 |
| `947a55b59` (`main`) | full matrix, dispatch `35620290379` | 669.8 / 701.2 | 84/85 | 71,150/69,802 |
| `947a55b59` (`main`) | full matrix, dispatch `35629011191` | 597.9 / 678.1 | 101/100 | 85,702/85,060 |
| `947a55b59` (`main`) | **`--repo jupyterlab` alone**, dispatch `35616093361` | 599.3 / 598.8 | 78/76 | 68,417/67,559 |

Four full-matrix observations at the old head sit between 596.3 and 606.1 MB,
within 9.8 MB of one another. Eight at the new head and `main` sit between
597.9 and 779.5 MB. Seven of those eight are at 669.8 or above; the eighth is
597.9, squarely in the old head's range.

So the honest statement is about frequency, not about two clean ranges. The old
head produced a high reading zero times in four; the new head and `main`
produced one seven times in eight. That difference is unlikely enough to be
chance (Fisher exact on 4 low / 0 high against 1 low / 7 high, p = 0.010) that
the binary is clearly implicated, but the
newer binary does not produce the high value *every* time, and any claim that
the two heads occupy non-overlapping ranges is wrong. An earlier revision of
this entry said exactly that, on the first six observations; the seventh and
eighth refuted it.

#### Why it never reproduced, and the control that broke the explanation

The last row of the A/B looked like the reason. `main` measuring `jupyterlab`
**on its own** reads 599.3/598.8 — the old head's number, from a binary that
contains the step — so the entry concluded that the extra memory only appears
inside the full five-repository matrix, and that any A/B measuring the
repository by itself sees nothing. That is what the earlier +2.9% local
comparison had reported too.

That explanation is wrong, and the same configuration refutes it. Dispatch
`35632895025` is `--repo jupyterlab` alone, on `main`, with everything else
held — and it reads **719.4 / 740.9**. The difference from `35616093361` is the
host: the callgraph build took 102.7/101.9 s there against 68.4/67.6 s here.
The matrix was never the variable. Elapsed build time is, because it is what
decides whether the ninety-second inspect timer below goes off inside the build
or after it. What the matrix usually adds is simply *time*: it runs the same
build on a busier machine, and a longer build wins the race. Measured alone on
a fast host the callgraph build takes 68,417/67,559 ms; inside the matrix it
has taken 85,060 to 106,834 ms.

#### It is only `jupyterlab`, and the host matters only through the clock

The same runs, old head against `main`, for every other repository:

| Repo | `7a936156c` | `main` dispatch A | `main` dispatch B |
| --- | ---: | ---: | ---: |
| `redox` | 131.9 / 126.2 | 129.2 / 134.9 | 119.6 / 123.4 |
| `typescript-eslint` | 801.4 / 848.6 | 821.2 / 817.1 | 815.6 / 841.0 |
| `hugo` | 420.7 / 421.1 | 430.4 / 424.7 | 432.1 / 458.1 |
| `synthetic-24k` | 59.3 / 59.9 | 59.1 / 59.7 | 60.1 / 60.2 |

Every one of those overlaps between the two heads. Only `jupyterlab` separates,
and the reason is below: it is the only corpus in the matrix whose callgraph
build is still running when the process's own Tier-2 clock goes off at ninety
seconds.

Host speed alone is not the variable, and the old head proves it: it ran on the
slowest host of the five dispatches (438.3 s, and the longest `jupyterlab`
callgraph build of any run at 106.8 s) and still landed in the low range. A
slow machine was not sufficient. On `main` it is: a build long enough to still
be running at ninety seconds is exactly what produces the high state, which is
why the same binary reads high on one host and low on another.

#### The bisect does not converge, and the mechanism did instead

Every full-matrix measurement taken, one row per dispatch, in window order.
"Low" means a reading near 598, "high" means 668 or above; no observation has
ever landed between 606.1 and 668.0.

| Position | Commit | Peak RSS MB, run-1 / run-2 | Low | High |
| ---: | --- | ---: | ---: | ---: |
| 0 | `7a936156c` | 596.3 / 598.0 | 2 | 0 |
| 0 | `7a936156c` | 606.1 / 599.3 | 2 | 0 |
| 73 | `f5c051dd4` | 601.2 / 668.0 | 1 | 1 |
| 110 | `908f04034` | 680.9 / 595.8 | 1 | 1 |
| 146 | `8802cf0fb` | 719.8 / 753.2 | 0 | 2 |
| main | `947a55b59` | 779.5 / 729.8 | 0 | 2 |
| main | `947a55b59` | 669.8 / 701.2 | 0 | 2 |
| main | `947a55b59` | 597.9 / 678.1 | 1 | 1 |
| after main | `52eca0200` | 731.3 / 719.5 | 0 | 2 |
| after main | `52eca0200` | 740.7 / 721.9 | 0 | 2 |
| after main | `52eca0200` | 754.3 / 748.3 | 0 | 2 |

The empty band between 606 and 668 is the thing to notice. Across twenty-two
observations the metric has never once landed in the middle: it is either about
598 or it is 668 and up. This is not a value with a wide spread, it is a value
with two states. The last three rows are the phase-instrumented dispatches that
named the cause, and they did not fill the band either.

What the binary changes is how often the high state is reached — zero times in
four at the old head, seven times in eight at the new head and `main`. That is
enough to implicate the binary (Fisher exact on 4 low / 0 high against 1 low /
7 high, two-tailed p = 0.010) and not enough to
classify a single candidate, which is what a bisect needs.

The two interior candidates show the cost directly. Each split its own two runs
across the empty band — 601.2 against 668.0, and 680.9 against 595.8. Judging
them by the gate's two-run minimum puts both "before the step" and returns a
window of commits 111–146; judging them by the maximum puts both "after" and
returns commits 1–73. The same measurements yield opposite windows depending on
an arbitrary choice, so they yield neither. `main` itself later produced a
597.9/678.1 run, which is the same split at a head that is definitely "after":
proof that the split does not mean "before".

So the bisect is not slow, it is blocked, and it was blocked from the first
interior measurement onwards. Two more halvings on a two-run verdict would have
named a commit with confidence and no basis. What localised it instead was
asking what the two states *are*, which took two dispatches rather than
sixteen.

#### The split is real memory, not a missed sample

The obvious suspicion was the instrument. `peak_rss_mb` is the maximum of a
`ps -o rss=` poll taken every two seconds — 35 to 50 glimpses across a 70–107
second callgraph build — so a spike that opens and closes between two polls is
invisible, and "caught it on one run, missed it on the other" would explain a
split perfectly. The runs now also record `VmHWM`, the kernel's exact,
monotonic high-water mark, beside the polled figure. Dispatch `35629011191`:

| Repo | polled `peak_rss_mb` | exact `VmHWM` | poll missed |
| --- | ---: | ---: | ---: |
| `redox` | 142.9 / 141.4 | 142.9 / 141.4 | 0 / 0 |
| `typescript-eslint` | 812.4 / 841.8 | 905.8 / 906.3 | 93.4 / 64.5 |
| `jupyterlab` | 597.9 / 678.1 | 597.9 / 686.9 | 0 / 8.8 |
| `hugo` | 420.6 / 448.4 | 420.6 / 448.4 | 0 / 0 |
| `synthetic-24k` | 60.1 / 60.3 | 72.1 / 70.7 | 12.0 / 10.4 |

The suspicion was sound in general and wrong here. The poll really does miss
peaks: it loses 93 MB on `typescript-eslint`, whose polled pair scatters by
29.4 MB while its exact pair agrees to 0.5 MB. That is precisely the artefact
that was suspected — just on a different repository.

On `jupyterlab` the exact measurement straddles as well: 597.9 against 686.9.
The high-water mark is the true peak by construction, so the low run genuinely
never allocated what the high run allocated. The 89 MB is real memory, and the
two states are two different behaviours of the build, not two different views of
one behaviour.

That kills the cheap fix. Re-running the bisect against `VmHWM` would not
converge either, because `VmHWM` is bistable too.

Switching the *gated* metric to `VmHWM` is still worth doing on its own merits
— it is exact, free, and would stop the gate under-reporting
`typescript-eslint` by up to 93 MB — but it would invalidate all five baselines
at once and it would not have answered this question, so it is not part of this
change.

The phase data strengthens that case rather than weakening it. Sampling
resident memory four times a second instead of every two seconds recovers only
part of what the poll misses: on `jupyterlab` in dispatch `35632877267` the
two-second poll saw 731.3 MB, the quarter-second trace saw 754.4 MB, and the
kernel's mark was 814.9 MB. The peak that matters is a transient allocation
inside a single Tier-2 category, so no polling cadence anyone would run in a
gate catches it reliably, and a faster poll mostly buys a number that is wrong
by less. What the phase data does *not* say is that `VmHWM` would have stopped
this row flapping: it is bistable too, for the same reason the polled figure
is. The two decisions are independent.

#### The mechanism, measured

The step is not in the cold build. It is the Tier-2 inspect plane —
`dead_code`, `unused_exports`, `duplicates`, `cycles`, `complexity` — running
inside the same process the matrix is measuring, sometimes on top of the
callgraph build instead of after it. Two peaks that add when they coincide is
the shape the previous entry predicted; it just was not the WAL.

Sampling per phase rather than per process is what shows it. `oss-matrix.py`
now reads `VmHWM` and `VmRSS` from `/proc` four times a second and labels every
sample with what each plane was doing, so every step of the high-water mark is
charged to the phase that took it, and the trace is written beside the AFT log
as `phase-memory.csv`. The high-water mark is what makes that work: it is
monotonic, so growth between two samples belongs to whatever ran between them.

Two triggers put Tier-2 work inside the measured window:

- `configure_warm`, which comes due `TIER2_REFRESH_COLD_CACHE_DELAY` — ninety
  seconds — after configure (`crates/aft/src/inspect/tier2_scheduler.rs`);
- `pull`, requested the moment the callgraph store becomes ready
  (`crates/aft/src/context.rs`, in the callgraph-store access path).

The harness closes stdin about a second after the callgraph's first query, so
the process normally dies before a refresh can do much. What decides the
outcome is how long the callgraph build runs:

| Dispatch | `jupyterlab` callgraph build | Tier-2 inside the measured window | peak RSS MB |
| --- | ---: | --- | ---: |
| `35616093361`, `--repo jupyterlab` | 68.4 / 67.6 s | none: the process exits at ~70 s | 599.3 / 598.8 |
| `35629011191`, full matrix | 85.6 / 84.9 s | run-2 only: `pull` at ready, one 641 ms snapshot | 597.9 / **686.9** |
| `35632877267`, full matrix | 105.7 / 104.7 s | both runs: `configure_warm` at 90 s, all five categories | **814.9 / 802.9** |
| `35640483469`, full matrix | 97.6 / 98.9 s | both runs: `configure_warm` at 90 s, all five categories | **814.1 / 807.9** |

The last column is `VmHWM` where it was recorded, and the polled figure for the
first row, which predates it.

`jupyterlab` is the only corpus in the matrix that can reach the ninety-second
trigger at all. `synthetic-24k` is ready in 10 ms, `redox` in 4.4 s, `hugo` in
41.7 s, `typescript-eslint` in 52.2 s, and every one of those processes exits a
second or two after its own build. `jupyterlab` takes 67 to 107 seconds, so
ninety seconds falls *inside* its build on a slow host and *after* it on a fast
one. That is the whole of "only `jupyterlab` separates", and it is why the
repository measured on its own never showed it: alone it builds in 68 seconds.

When the trigger lands inside the build, the two peaks add, and the trace
charges the overlap rather than the stage underneath it. Dispatch
`35640483469`, high-water growth in MB per phase:

| Phase | run-1 | run-2 |
| --- | ---: | ---: |
| `extraction/ready` | +393.9 | +364.8 |
| `extraction/streaming` | +95.7 | +100.7 |
| `resolution/ready` | +107.0 | +143.3 |
| `resolution/ready+tier2:unused_exports` | +60.4 | +63.1 |
| `resolution/ready+tier2:duplicates` | +20.7 | +20.0 |
| `resolution/ready+tier2:dead_code` | +0.7 | +8.1 |
| **charged to a Tier-2 overlap** | **81.9** | **91.2** |

Against an 89 MB gap between the two states. The allocation is also transient
— in dispatch `35632877267` resident memory at the largest single step was
754 MB while the mark went to 814.9 — which is why the two-second poll reported
731.3 MB for a run the kernel scored at 814.9.

When it lands after the build instead, the build's own transient memory has
already been freed and only the Tier-2 structure is added. Dispatch
`35629011191` run-2 shows the `pull` trigger firing at ready, one
`tier2_callgraph_snapshot` over 2,079 files / 3,886 exports / 104,207 edges,
and +89 MB. Its run-1 shut down before the snapshot started and stayed at
597.9 MB. Those are the two states the twenty-two observations are split
between.

The same dispatch shows why no other repository moves even when its refresh
does fire. `typescript-eslint` ran the snapshot in run-2 and not in run-1, and
its exact pair still agrees to 0.5 MB (905.8 against 906.3): peak RSS is a
maximum, and a 25,778-edge snapshot added after a build that already peaked at
906 MB never becomes the maximum. `jupyterlab` is the one corpus with both the
largest callgraph in the matrix and a build peak small enough not to hide it.

#### Why the old head never reached either state

The old head does not schedule Tier-2 work in this harness at all. In dispatch
`35622032508` (`7a936156c`, full matrix) no git repository logs a single
`tier2 refresh scheduled` line — not `jupyterlab`, whose build ran 106.7 s and
so passed ninety seconds twice over, and not any of the others. On `main` every
repository logs one.

The Tier-2 scheduler is ticked from the watcher drain, and this corpus is
static: nothing changes on disk during a run. Before commit `1e0b39cb9`
("mason: pump the tier-2 refresh scheduler while a root is quiet") every tick
site sat behind a drain that had paths to apply, so with no file changes the
scheduler was never asked whether anything was due. That commit added the
missing one: a drain pass that finds nothing left to apply now evaluates the
scheduler. It sits at position 26 of the 207-commit bisect window, and it is
why the frequency went from 0-in-4 to 7-in-8.

So the binary really was implicated, the p = 0.010 was not a coincidence, and
the commit lies inside the window a two-run *maximum* would have returned
(1–73) rather than the two-run minimum's (111–146). That is worth keeping. When
the effect is "a race became possible", a candidate that reaches the high state
even once is after the step, while a candidate that never reaches it is only
weak evidence of being before it — the minimum, which is the gate's own rule,
is the wrong summary for that question. It is the same lesson as the flapping
row below.

#### What it is, and who owns it

It is not a price of the cold build and it is not noise. It is real work AFT
does for itself — pre-warming inspect results so the first `dead_code` query is
cheap — landing inside a measurement that claims to be about a cold index
build. That is two problems with two owners:

- **The measurement.** The matrix measures a process, and the process does more
  than the matrix asked it for. Whether the gate should include the Tier-2
  pre-warm (always, by waiting for it) or exclude it (always, by configuring it
  off) is a scope change that moves every baseline, so it is written down here
  rather than taken quietly. For reference, excluding it should read about
  598 MB for `jupyterlab`, which is what the committed baseline already says.
- **The behaviour.** Whether a ninety-second warm timer should start a
  five-category scan on top of a still-running cold build is a question about
  `crates/**`, not about this directory. The cold-build limiter admits two
  concurrent builds, so the inspect refresh is let through while the callgraph
  build is still going and their peaks add; nothing was deferred in any run
  measured here. The files are `crates/aft/src/inspect/tier2_scheduler.rs`
  (`TIER2_REFRESH_COLD_CACHE_DELAY`, and the `pull` trigger, which is not
  behind that delay) and `crates/aft/src/context.rs` (`start_tier2_refresh`,
  and the `request_tier2_refresh_pull` call on callgraph-store ready). Nothing
  in this directory changes them.

What is settled either way: the 89 MB was never a cold-build cost, so nothing
about it belongs in a cold-build baseline.

#### The row no longer flaps

The baseline is unchanged at 596.3 MB and `jupyterlab` keeps failing.

That is deliberate. The high state is real memory, reproducible, and still
present in `main` — which is the definition of something a cost gate should be
red about. Re-baselining to 730 MB would record the step as a price without
anyone having established what was bought, and now that the cause is known it
would be recording an inspect pre-warm as the cost of a cold build.

What has changed is that a green night on this row now means something. With
the high state reached on roughly seven runs in eight, a two-run minimum landed
low often enough that `jupyterlab` passed occasionally for no reason anyone
should trust: the run that observed 597.9 and 678.1 passed every tolerance,
because the minimum was compared and the other observation was dropped.

The comparator now records that this metric has two states and reports which
one it observed, on every run:

```
BIMODAL jupyterlab peak_rss_mb: runs 597.9/678.1 against recorded states
low<=606.1 high>=668 -> straddle; the two runs landed in different recorded
states, so the two-run minimum would report the low one and pass on a metric
that was also observed high
```

The rule is in `BIMODAL_BANDS` in `cost-gate.py`, with the observations behind
it. A run that reaches the high state fails whether or not the high state fits
under the tolerance that night — several high readings do fit, which is the
other half of why this row used to flap. Two low runs still pass, and the line
says that is all they are. An observation *inside* the band fails too, with a
different message: the band is a claim about measurements, so a measurement
that contradicts it has to be re-derived rather than absorbed. Delete the entry
when the metric stops having two states.

Every run also prints where its high-water mark was taken:

```
PHASES jupyterlab: extraction/ready=+393.9;method-dispatch/ready=+108.1;
                   resolution/ready=+107.0;extraction/streaming=+95.7;
                   resolution/ready+tier2:unused_exports=+60.4;... | ...
```

which is the same argument as the `OBSERVED` line one level down: the night
that needs a phase breakdown is the night nobody downloaded the artifacts for.

The tolerance is untouched. A 20% band is meant to absorb scatter around a
central value, and this metric has no central value to scatter around: it has
two states with an empty gap between them. Widening the band to span both would
not be calibrating a tolerance, it would be hiding a bimodality inside one, and
the band would then be wide enough to swallow a real change on top.

## Blessing an intentional cost change

Bless on the runner that does the gating. A local `--write-baseline` writes
`measured_on.platform` as the local platform, and the scheduled gate will then
refuse it — which is the behaviour that stops a repeat of the first seventeen
nights, not an obstacle to work around.

Dispatch the workflow with `write_baseline: true`, then take its result:

```bash
gh workflow run cost-gate.yml -f write_baseline=true
# when it finishes, download the run's artifact and inspect the candidate
gh run download <run-id> -D /tmp/cost-gate
diff -u scripts/telemetry/cost-baselines.json /tmp/cost-gate/cost-baselines.candidate.json
```

The candidate is uploaded for review, never committed by CI. If it is right,
copy it over `cost-baselines.json` and commit it with the change it blesses.

An already-finished run can also be blessed from its uploaded CSVs, which is
how a regression is signed off after the fact:

```bash
scripts/telemetry/cost-gate.sh --write-baseline-from /tmp/cost-gate \
  --measured-on linux-x86_64 \
  --provenance "nightly run <id>, <date>, <runner image>, head <sha>"
```

That path records `measured_on` from the arguments, so the file always says
where its numbers came from. It refuses anything that is not a complete
two-run matrix, and it reports `index_event` counts as absent when the results
carry no per-repository AFT logs rather than keeping an older capture's counts
beside new values.

A local `--write-baseline` remains available for a machine whose own baseline
you want:

```bash
scripts/telemetry/cost-gate.sh --write-baseline
scripts/telemetry/cost-gate.sh --repo redox --write-baseline
git diff -- scripts/telemetry/cost-baselines.json
```

The baseline records the AFT binary SHA-256, source commit, UTC date, the
platform it was measured on, the repository commit SHAs, tolerances, floors,
and the two-run selection rule. Review those fields and commit the JSON with
the intentional code change.
Do not bless a budget timeout or a missing structured event; fix the measurement
or the code first. Blessing a number you cannot explain is how a detector
becomes a rubber stamp — if a step has no named cause, leave the gate red and
write down what is known, as the `jupyterlab` entry above does.

## Scheduled gate

`.github/workflows/cost-gate.yml` runs only on the nightly schedule or through
`workflow_dispatch`; it is deliberately not part of the pull-request or
`main` push workflows. The dispatch input can select one repository when
triaging a regression. Workflow artifacts retain the CSV, Markdown summary,
runner output, and isolated AFT logs.

### jupyterlab peak_rss_mb stopped being bimodal (2026-09-21)

The recorded band (low at or below 606.1, high at or above 668.0) was measured
before the Tier-2 overlap fix landed. That fix stops a code-health scan starting
while the same project's callgraph cold build is still filling the store it
reads; jupyterlab's build runs about 97 seconds against a 90-second timer, so
the scan used to land on top of it.

Eight observations on main with the fix in place, across four full-matrix runs:

| run | observations (MB) |
|---|---|
| 35653903593 | 659.7, 589.7 |
| 35665060494 | 597.3, 657.7 |
| 35666564457 | 597.9, 608.7 |
| 35668013437 | 634.8, 598.8 |

Range 589.7 to 659.7. None reached the recorded high state, and four of the
eight landed inside the band recorded as empty. The two states have collapsed
into one, so the entry is deleted rather than re-banded — per the rule above it,
an entry is a claim about measurements and this one is falsified.

The baseline value stays at 596.3 with its 20 percent tolerance, giving a
ceiling of 715.6 MB. Every post-fix observation is under it. Re-centring on the
post-fix mean (about 618) would raise that ceiling to roughly 742 MB and weaken
the gate, so the tighter existing centre is kept.
