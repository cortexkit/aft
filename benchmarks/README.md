# AFT benchmarks

| Benchmark | Measures |
| --- | --- |
| [`aft-search/`](aft-search/) | Search retrieval quality on pinned corpora. |
| [`codegraph-replication/`](codegraph-replication/) | Structured retrieval cases with AFT, ripgrep, and file-listing baselines. |
| [`load-check/`](load-check/) | Read-only load and resource use through the service or the test pipe. |
| [`settle-time/`](settle-time/) | Cold index builds and resource use in a Linux container. |
| [`inspect-field-audit/`](inspect-field-audit/) and [`inspect-truth/`](inspect-truth/) | Inspect results compared with tool-specific evidence. |

The stdin benchmarks use `aft-pipe`, a test program. Build one with:

```bash
cargo build --release -p agent-file-tools --bin aft-pipe --features wasm-grammars,stdin-loop
```

Add `built-in-windows-launcher` on Windows. Use an explicit binary path to
measure an older revision whose `aft` still serves stdin. Measurement results do
not verify any published executable. Service benchmarks still use `aft`.

The [OpenCode agent comparison](codegraph-vs-aft-agent/) and
[CodeGraph bridge comparison](codegraph-vs-aft-retrieval/) are archives.
Their recorded results remain available, but their drivers no longer run here.
The OpenCode exercise and SWE-bench comparisons are also frozen. Their old drivers
are in the pre-split AFT 0.82.0 checkout (`abb867fb4fe5ae8fdce62255596b773e16675c0a`).
