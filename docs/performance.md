# Performance

## Looking up a known subject or claim

On December 3, 2026, we compared `v0.2.0` (`c187f26`) with the changes on
`main`. Both release builds used the same 100,000-claim log, 20 project
scopes and a warm filesystem cache on Linux x86-64 (AMD EPYC 9V74).
Each reported value is the median p95 of three paired runs, alternating
which build ran first. Each operation sampled 200 positions spread through
the log, except scope browsing, which visited all 20 scopes. Subjects matched
1.04 claims on average. Workloads with common subjects can return many more.

| Operation | v0.2.0 p95 | Main p95 | Speedup |
|---|---:|---:|---:|
| Engine, exact subject, compact cards | 2.586 ms | 5.12 µs | 505× |
| Engine, three search words plus exact subject, compact cards | 7.264 ms | 12.47 µs | 583× |
| Engine, resolve a unique 24-hex-digit ID prefix | 545 µs | 1.74 µs | 313× |
| Engine, exact subject, default card expansion | 2.594 ms | 47.60 µs | 54.5× |
| Engine, browse a whole project, compact cards | 2.991 ms | 0.741 ms | 4.0× |
| Daemon, exact subject, default card expansion | 2.755 ms | 0.140 ms | 19.6× |
| Daemon, three search words plus exact subject, default expansion | 7.621 ms | 0.140 ms | 54.3× |
| Daemon, show full claim by prefix | 0.844 ms | 0.106 ms | 8.0× |
| Daemon, show full claim by full ID | 0.135 ms | 0.097 ms | 1.4× |

The daemon timings include request encoding, transport over one persistent
Unix socket and response decoding in Python. Model inference, process startup
and network calls fall outside these measurements. The replayed process used
117.1 MiB on v0.2.0 and 115.9 MiB on main.

An exact subject lookup now follows the existing entity or scope postings.
For selective text queries the engine scores those documents using the same
corpus-wide BM25 statistics. A sorted ID index resolves prefixes with a range
lookup. For a full claim, the engine seeks into the checksummed log with an
anchor every four single-event records. Each index is rebuilt on open from
the existing log.

The engine comparison froze the scoring clock and checked the complete
serialized results, including IDs, order and scores. A second fixture
exercised expanded fields, quotations, long statements and replacement
history. Daemon comparisons allowed for score decay between runs. Both builds
returned 35 of 36 expected memories in the top eight on the repository's 24
offline probes across 12 scenarios. Neither build abstained on the two probes
where the harness expected an empty answer. These results measure retrieval.

To repeat the engine comparison, seed a fresh directory once and reuse it for
both builds. Copy `examples/bench.rs` and `examples/bench/lookups.rs` from
`crates/hivemind-engine` into the corresponding directories of a v0.2.0
checkout to run the same benchmark there.

```sh
store=$(mktemp -d)
cargo run --release --locked -p hivemind-engine --example rss_harness -- --seed-log --dir "$store" 100000
cargo run --release --locked -p hivemind-engine --example bench -- --lookup-store "$store"
```

For the socket measurement, start each build's `hivemindd --dir "$store"`
in turn. Run `python3 scripts/bench-daemon.py "$store"` from another shell
with the same path. CI also checks the compact exact-subject and ID-prefix
paths against a 500 µs p95 budget at 100,000 claims.

## v0.1.0 measurements

Measured on 2026-11-16, Linux/x86_64 cloud workspace, release build, no
embeddings. Claims are synthetic code/debugging memories across 20 project
scopes. Measurements are engine calls; they do not include agent/network time.
The generator seed is `0x9E3779B97F4A7C15`. Filesystem caches are warm.

## Same-host comparison at 20,000 claims

The baseline is commit `a4220bb`. Both runs use the same claim generator,
queries and release settings. Latencies vary with shared-host load; the table
uses the final run, rather than the fastest observed sample.

| Metric | Before | v0.1.0 |
|---|---|---|
| Scoped recall p95 (200 queries) | 0.315 ms | 0.168 ms |
| Global recall p95 (100 queries) | 2.926 ms | 1.004 ms |
| Durable write p95 (200 writes) | 1.205 ms | 0.789 ms |
| Replay RSS | 61.5 MiB | 38.4 MiB |
| Ingest without fsync | 4,714 claims/s | 6,276 claims/s |

## Default-capacity latency: 100,000 claims

`cargo run --release --locked -p hivemind-engine --example bench -- 100000 --check`
exercises the normal `remember` path, reopens the store, recalls sampled
queries, expands full claims by id, and acknowledges 200 additional writes
only after fsync. Benchmark options reserve those 200 extra rows; the product's
default admission cap remains 100,000.

| Metric | p50 | p95 | p99 | CI p95 ceiling |
|---|---|---|---|---|
| Scoped recall | 0.691 ms | 1.098 ms | 1.435 ms | 50 ms |
| Global recall | 6.984 ms | 8.286 ms | 9.676 ms | 50 ms |
| Expand full claim | 0.036 ms | 0.154 ms | 0.278 ms | 20 ms |
| Durable write | 1.620 ms | 3.074 ms | 3.391 ms | 20 ms |

All 200 sampled scoped queries returned a card. Replay took 2.17 s; process
RSS after replay was 122.8 MiB and 124.8 MiB after query/write samples. Normal
write-path ingest without fsync averaged 1,403 claims/s across the growing
100k store. This is a synthetic retrieval/latency check, not an agent outcome
study or a concurrent-service throughput benchmark.

CI runs this 100k workload with explicit latency ceilings and a 256 MiB
synthetic-process RSS budget, plus workspace and durability tests.

## Replay-only footprint and scale

```sh
cargo run --release --locked -p hivemind-engine --example rss_harness -- \
  --seed-log --max-rss-mb 2048 10000 100000 1000000
```

`--seed-log` validates/encodes claim events directly into the log without
running similarity search during generation. The store still performs full
validated replay to build its projections. These numbers measure replay and
footprint, not normal ingest speed. RSS is `ps -o rss=` KiB divided by 1024.

| Claims | Before RSS | v0.1.0 RSS | v0.1.0 replay |
|---|---|---|---|
| 10,000 | 25.8 MiB | 15.8 MiB | 0.19 s |
| 100,000 | 209.1 MiB | 117.0 MiB | 2.26 s |
| 1,000,000 | 1,675.8 MiB | 882.2 MiB | 23.99 s |

## Changes and operating envelope

- Filter irrelevant scopes/statuses before BM25 scoring while preserving the
  global corpus statistics. Tests compare filtered scores with unrestricted
  scores and ensure each candidate is checked only once.
- Inline singleton postings and compact dictionary keys; sort term frequencies
  without allocating a per-document hash table. Token admission at the cap is
  deterministic across replay.
- Share common applicability maps (bounded cache) and allocate lifecycle
  details only for claims that need them.
- Rebuild sparse seek anchors during log validation and maintain them on append.
  Reads seek near the requested offset, then validate the selected records.
  Full replay and `verify` still scan/validate the complete log. Segment and
  event formats are unchanged, including erasure replacements.
- Reuse the client socket reader and reap spawned daemon exits.

Provision at least 512 MiB per active store plus request/backup/embedding
headroom. Unique contexts, large claims, history and vocabulary alter RSS;
these synthetic budgets are not absolute memory bounds. Stores with an
explicitly raised 1M admission limit should provision at least 2.5 GiB per
store and allow ~24 s replay on a host like this one. Default remains 100k.
The 50 MB laptop goal remains unmet at 100k. Lexical search remains the default;
embeddings are optional and require a separate build/model budget.

## Scoped recall and reads during writes on `main`

Scope filters use sorted lists of document IDs to narrow lexical scoring and
the similarity search on `remember`. Scoring still uses the full corpus
statistics. Claim expansion and change feeds read the applied log while a
writer flushes its next record. The log reader validates each frame directly
in its reusable buffer. Existing stores open with the same format.

The following results are medians of three alternating runs against `8623163`
on one Linux x86-64 host. Both builds read the same warm, synthetic log with
100,000 claims spread over 256 scopes. Recall used 512 queries per case.
The mixed workload ran four writers with durable commits and a reader that
expanded existing claims about every 2 ms. Timings are engine calls.

| Operation | Baseline p95 | With changes p95 |
|---|---:|---:|
| Common terms, one scope | 1.259 ms | 0.146 ms |
| Common terms, eight scopes | 6.605 ms | 0.807 ms |
| Unique term, one scope | 7.12 µs | 7.01 µs |
| Expand a claim during concurrent writes | 1.869 ms | 0.280 ms |

Ordered results, scores and match counts agreed across 120 comparison queries.
Process RSS for this workload was 66.4 MiB before and 66.9 MiB with the scope
lists. The [default-capacity benchmark](#default-capacity-latency-100000-claims)
continues to check broader queries and disk flushes at 100,000 claims.
