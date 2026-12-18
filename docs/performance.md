# Performance

## Newest and oldest claims

Asking for the newest eight active claims in a 100,000-claim store took
**0.324 ms** at the median through a warm local daemon. The previous build
took 2.460 ms. Searching one project dropped from 0.687 to 0.318 ms.

| Request | Mean matches | `e18dc14` | `96990bc` |
|---|---:|---:|---:|
| `--latest` across projects | 100,000 | 2.460 ms | 0.324 ms |
| `--latest` in one project | 5,000 | 0.687 ms | 0.318 ms |
| `--latest --since` across projects | 1,025 | 0.388 ms | 0.320 ms |
| `--latest --since` in one project | 51.25 | 0.669 ms | 0.344 ms |
| `--timeline --since` across projects | 1,025 | 0.393 ms | 0.385 ms |
| `--timeline` across projects | 100,000 | 2.561 ms | 0.334 ms |
| Project timeline with `--ctx os=linux` | 1,673.05 | 0.846 ms | 0.885 ms |

**Where it helps.** When recorded timestamps are in order, a global or
single-project browse can read from the requested end, keep one page of
candidates and reuse active or historical counts. Narrow windows seek into
the existing rows and project indexes. Assertion offsets stay ordered even
after a clock rollback. A time-ordered read then compares timestamps
explicitly. These changes require no log migration.

**Where it still scans.** Counting context or kind matches can require
checking the whole window. The context-filtered timeline took about 5%
longer in this sample. The short global timeline showed little change.
Text search, mixed project lists and relevance ranking use separate
selection paths. The table measures the default lexical setup.

**Reproduction.** Use the [synthetic fixture below](#catching-up-on-filtered-changes)
and run `python3 scripts/bench-daemon.py --recent STORE` with the same script
and store for each daemon. The script selects the timestamp of the assertion
1,000 events from the end for `--since`. Ties can include extra claims.
Project cases rotate through all 20 projects. Each cell is the median of
six run medians, with 100 requests per run. We ran three rounds per process
and reversed the build order for the second pair on Linux x86-64 with
a four-CPU quota, Xeon Platinum 8573C and Rust 1.100.1. Timing includes
the Unix socket round trip and JSON decoding. Startup and result hashing
are excluded.

All seven cases returned matching digests across both builds after removing
wall-clock-dependent scores. A separate engine comparison with
`bench --lookup-store STORE` fixed the clock and matched all eight result
digests, including scores and order for 44 ranking and timeline probes.
Replay used 115.9 MiB in both runs on this fixture.

## Browsing by time and relevance

We compared `c731c06` and `9c69d9c` on one read-only log of
100,000 synthetic claims across 20 projects. The table shows median request
latency through a running `hivemindd` with the default limit, token budget
and expansion settings. The text query was `build fails`.

| Request | Mean matches | Before | After | Speedup |
|---|---:|---:|---:|---:|
| `--timeline` across projects | 100,000 | 26.59 ms | 2.78 ms | 9.6× |
| `--timeline` within one project | 5,000 | 2.34 ms | 0.78 ms | 3.0× |
| Project timeline with `--ctx os=linux` | 1,673 | 2.19 ms | 0.83 ms | 2.7× |
| Text search with `--timeline` | 24,928 | 15.18 ms | 1.88 ms | 8.1× |
| Relevance across projects | 100,000 | 25.17 ms | 6.82 ms | 3.7× |
| Text search by relevance | 24,928 | 12.70 ms | 8.50 ms | 1.5× |

The engine still checks filters and counts all matches. For `--timeline`
and `--latest` it selects the requested rows by recording time before
computing scores. If a clock moved backwards it compares timestamps
explicitly. Engine queries with a score floor or temporal neighbors keep the
full scoring pass. Relevance queries keep just a document number and score
per match. A per-query cache reuses applicability results for up to four
shared condition sets. Gains depend on the number of matches and how often
their conditions repeat.

Each latency is the median of six run medians per release build, with 20 requests
per run. We ran three rounds per process and reversed build order for the second
pair on Linux x86-64 (Xeon Platinum 8573C, four vCPUs, Rust 1.100.1).
The client timed requests over one Unix socket per run, including JSON
decoding and excluding startup and hashing.

To reproduce, follow the [fixture steps below](#catching-up-on-filtered-changes)
and run `python3 scripts/bench-daemon.py --browse STORE` against each daemon
using the current script for both builds.
The timeline digests matched across both builds after dropping time-dependent
scores. Relevance ties shifted as scores aged, including between runs of the
same binary. To compare exact scores and order, stop the daemon and run
`cargo run --release --locked -p hivemind-engine --example bench -- --lookup-store STORE`
with the current `examples/bench/lookups.rs` in each build. It freezes the
clock at the last event. All 44 browse responses produced the same combined
digest across builds, including scores, flags and expansions.

## Catching up on filtered changes

We read the same 100,000-claim synthetic log through `hivemindd` at
`4591874` and `3c018da`. The client requested up to 100 events per page
from offset zero over a persistent Unix socket. A worker interested
in facts for one of 20 projects received 1,262 events. A second filter
selected a project with no events.

| Request | Matches | Pages | Before | After | Speedup |
|---|---:|---:|---:|---:|---:|
| `changes_since` | 1,262 | 13 | 399.7 ms | 57.7 ms | 6.9× |
| `watch_changes` | 1,262 | 98 | 336.6 ms | 76.9 ms | 4.4× |
| `changes_since` | 0 | 1 | 285.6 ms | 25.6 ms | 11.1× |
| `watch_changes` | 0 | 98 | 323.9 ms | 47.5 ms | 6.8× |

Each time is the median of six complete reads per build on Linux x86-64
(Xeon Platinum 8573C, four vCPUs, Rust 1.100.1). We ran three reads per
process, switching the build order for the second pair. Timings sum the
requests, including transport and client JSON decoding. We excluded startup
and digest calculation. The SHA-256 digest of all pages, including events and
cursors, matched across builds for every case.

The engine walks the existing claim rows in log order. It checks each frame's
checksum and counts its bytes and events against the watch scan budget.
For an assertion it can check the ID, scope and kind before decoding the
payload. Other events still need decoding to identify their primary claim.
The gain depends on how many assertions the filter can rule out. A watch
can return an empty page after scanning 1,024 events or 1 MiB. The
[catch-up command](operations.md#catch-up-and-resume) follows those cursors.

To reproduce, build both revisions with the same toolchain and flags. Seed
the store once, then run each daemon in turn with the same store path.

```sh
cargo build --release --locked -p hivemind -p hivemind-engine --bins --example rss_harness
store=$(mktemp -d)
target/release/examples/rss_harness --seed-log --dir "$store" 100000
echo "$store"
target/release/hivemindd --dir "$store"
```

In another shell, run `python3 scripts/bench-daemon.py --feed STORE` using the
printed path and the current script for both daemons. Keep the fixture
read-only during the comparison. Compare the `digest` and `elapsed_ns`
fields for each method and scope.

## Live update delivery

The release benchmark starts a daemon or an authenticated shared server, arms
independent workers on the same project and claim kind, then writes a claim
with fsync enabled. For each write it compares the event ID and offset at
every worker with the writer's receipt. **Last worker** is the time from
sending the write until the client has decoded the matching event on every
connection. Each case uses 100 writes after warm-up. The harness also tests
catch-up in one-event pages after a disconnect and rejected cross-tenant HTTP
access. A failed delivery fails the run.

```sh
cargo build --release --locked -p hivemind
python3 scripts/bench-watch.py --subscribers 1 8 64 --rounds 100 --idle-seconds 10
python3 scripts/bench-watch.py --transport http --subscribers 256 --rounds 100 --idle-seconds 10
cargo run --release --locked -p hivemind-engine --example rss_harness -- --seed-log --dir /tmp/hive-seed 100000
python3 scripts/bench-watch.py --seed-store /tmp/hive-seed --subscribers 64 --rounds 100 --idle-seconds 10
```

Tests run over Unix sockets and loopback HTTP/1.1 on Linux x86-64 (AMD EPYC
9V74, 4 vCPU quota, overlayfs). Each worker holds a connection. HTTP uses
machine OAuth and four Tokio workers. The harness disables its own server's
per-principal rate limit because all simulated workers use one credential.
The 100k fixture runs on a copy with extra admission capacity for the test
writes. Idle CPU is the percentage of one core over the sampling window.
Off-host transport adds network latency.

| Store before the test | Workers | Transport | Last worker p50 | Last worker p95 | Last worker p99 |
|---|---:|---|---:|---:|---:|
| Fresh | 64 | Unix | 2.57 ms | 5.72 ms | 9.44 ms |
| Fresh | 64 | HTTP | 4.27 ms | 6.68 ms | 8.26 ms |
| Fresh | 256 | HTTP | 13.75 ms | 20.82 ms | 36.35 ms |
| 100k claims | 64 | Unix | 3.73 ms | 6.95 ms | 29.41 ms |
| 100k claims | 64 | HTTP | 5.23 ms | 8.32 ms | 9.51 ms |

Across the nine cases (1, 8, 64 and 256 workers), all 53,000 expected
deliveries matched their receipts. At 100k claims with 64 workers, p95 time
from decoding the writer's receipt to decoding a worker's copy was 1.15 ms
over Unix and 1.48 ms over HTTP. A worker can see an event before the writer
has finished reading its receipt.

After ten idle seconds with 64 workers connected to the 100k store, the
Unix daemon used 123.13 MiB RSS (+1.92 MiB over baseline) and 3 threads.
The HTTP server used 129.46 MiB (+2.96 MiB) and 5 threads. Idle CPU was
0.4% of one core for Unix and zero ticks for HTTP at 10 ms sampling granularity.
The runtime uses additional blocking workers while it reads the log or writes
to storage. The 256-connection HTTP case used 20.54 MiB on a fresh store.

Repeating the fresh 64-worker case three times produced last-worker p95s
of 3.28–5.72 ms on Unix and 5.81–10.88 ms on HTTP. Each run delivered all
6,400 events. These cases use one writer and measure the time to reach
subscribers. The roadmap includes concurrent writers and off-host workers.

### Short-lived local clients

The first watch implementation retained the previous daemon's thread per
connection and 50 ms accept-loop sleep. The shipped daemon waits for socket
readiness and services idle connections on one shared asynchronous runtime.
With 64 connected workers, the initial implementation held 67 idle threads.
The shipped daemon held three.

In a separate run a fresh CLI process performed each write while subscribers
were already waiting. The daemon stayed up and the OS cache was warm.
We alternated the two implementations and varied request timing across the
old 50 ms accept interval. The baseline here is the implementation measured
during this change. Both versions supported the same watch protocol.

| Operation at p95, 100 writes per case | Initial implementation | Async daemon |
|---|---:|---:|
| New `remember` process to one waiting worker | 51.58 ms | 9.05 ms |
| New `remember` process to the last of 64 waiting workers | 79.61 ms | 20.97 ms |
| New `watch --once` process to catch up to a write, with 64 other workers | 72.48 ms | 9.85 ms |

Run the same client workload with
`python3 scripts/bench-watch.py --cold-cli --transport unix --subscribers 1 64 --rounds 100`.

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
