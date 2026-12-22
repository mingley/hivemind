# hivemind

**Durable shared memory for coding agents, written in Rust.**

Save a decision with the code that supports it. Let the next agent pick up
the work, see what changed since its last turn, and check whether the
decision still applies. Hivemind runs locally or on a shared server. Its
default search needs no model or external database.

[Build from source](#try-it) · [Install v0.2.0](docs/quickstart.md) ·
[Connect an agent](docs/setup-mcp.md) · [Run a server](docs/operations.md)

| I want to… | Start with |
|---|---|
| Pass work between agents | [Use a lease and an incremental brief](#hand-work-to-another-agent) |
| Find the newest decision or review its history | [Browse recent work](#pick-up-recent-work-on-main) |
| Create one decision per subject | [Guard a write](#share-a-decision-by-subject-on-main) |
| Process every update, including retractions | [Watch and resume](docs/operations.md#catch-up-and-resume) |
| Check a JSONL or Markdown file before importing | [Preview an import](docs/operations.md#preview-an-import) |
| Check latency and memory use | [See measured workloads](docs/performance.md) |

## Try it

For the current `main` features, use Rust 1.100 or newer and install the
Protocol Buffers compiler (`protoc`). Run these commands from the repository
root. Keep both binaries together so the CLI can start the daemon. The example
uses a temporary store and `jq` to read the claim ID from the receipt.

```bash
cargo build --release --locked -p hivemind
export PATH="$PWD/target/release:$PATH"
demo=$(mktemp -d)

claim=$(hivemind --dir "$demo" --json remember "Linking fails with _SSL_CTX_new not found on macOS arm64; set OPENSSL_DIR to brew openssl@3" \
  --kind solution --scope project:acme/api \
  --about pkg:cargo/openssl-sys --when os=macos --when 'dep:cargo/openssl-sys=>=0.9.100, <0.10' \
  --field fix='export OPENSSL_DIR=$(brew --prefix openssl@3)' \
  --quote 'ld: symbol(s) not found for architecture arm64' | jq -r .claim)

hivemind --dir "$demo" recall _SSL_CTX_new --ctx os=macos --ctx dep:cargo/openssl-sys=0.9.103
hivemind --dir "$demo" show "$claim"
hivemind --dir "$demo" recall _SSL_CTX_new --ctx os=linux
```

The macOS query finds the fix. The Linux query excludes it because the
conditions differ. For your own projects, omit `--dir` to use the default
`~/.hivemind/store`, or set `HIVEMIND_DIR` in each terminal. Run
`hivemind --help` for all commands or [connect an agent](docs/setup-mcp.md).

### Hand work to another agent

Build from `main` for this example. Two agents share a temporary store. The
reviewer saves a starting point. The writer reserves one task and records
what the reviewer should do next.

```bash
demo=$(mktemp -d)
checkpoint=$(hivemind --dir "$demo" --as reviewer --json brief --scope project:parser)
token=$(hivemind --dir "$demo" --as writer --json lease acquire parser:comments \
  --ttl-secs 300 | jq -er .lease.token)

hivemind --dir "$demo" --as writer remember "Comment parsing is ready for review" \
  --scope project:parser --kind handoff --lease parser:comments --lease-token "$token" \
  --field goal="Preserve source locations" --field done="Added byte offsets" \
  --field remaining="Check multibyte input" --field next_step="Run the UTF-8 fixtures" \
  --idempotency-key "comments-handoff-$token"
hivemind --dir "$demo" --as writer lease release parser:comments "$token"

hivemind --dir "$demo" --as reviewer brief --scope project:parser --kind handoff \
  --store-id "$(jq -r .store_id <<<"$checkpoint")" \
  --since-offset "$(jq -r .as_of_offset <<<"$checkpoint")"
```

The last command includes the new handoff and its next step. Use `--json`
to save another checkpoint. The brief ranks active, trusted claims within a
token budget. Use [`watch`](#follow-a-teammates-updates-on-main) when you
need every event, including changes to earlier claims.

To check who holds the task, run `hivemind --dir "$demo" lease show parser:comments`.
The CLI shows the expiry in UTC and whether the lease is active. For scripts,
add `--json` to read `expires_at` in Unix milliseconds and `released` as a boolean.

The lease guard is opt-in. Hivemind checks the holder, token and expiry in
the same operation that records the claim. After release, a stale worker's
next guarded write fails. Retrying the original request with the same key
returns its receipt. See [agent calls and recovery](docs/setup-mcp.md#coordinate-a-handoff)
for the MCP equivalent.

### Share a decision by subject on `main`

Two agents can agree on a subject such as `deploy:billing`. The first command
creates a decision and tags it with that subject. If another agent has already
created an active claim for the same subject in this scope, the command
reports a conflict with the existing claim ID.

```sh
hivemind remember "Billing rolls out to staging first" --kind decision \
  --scope project:billing --if-absent-about deploy:billing
hivemind recall --scope project:billing --about deploy:billing
```

To update the decision, set `CLAIM_ID` to the ID you read and tag the replacement
with the same subject. A competing update to that revision makes this write
fail, so the agent can read the winner before deciding what to change.

```sh
hivemind remember "Billing now rolls out through a canary" --kind decision \
  --scope project:billing --about deploy:billing --supersedes "$CLAIM_ID"
hivemind recall --scope project:billing --about deploy:billing --timeline --since 7d
```

For file evidence on a conditional create, store it with `hivemind put` and
pass its hash through `--evidence-artifact`. The MCP equivalents are
`if_absent_about` and `evidence_artifacts`.

With or without a running daemon, `remember` shows similar active claims
in the same scope after a new write. If you retry `remember` or `feedback`
with the same principal and idempotency key, the CLI marks the write as
already recorded and shows its original offset. Scripts can read `replayed`
and `offset` with `--json`.

### Pick up recent work on `main`

To see the three newest active decisions from the last week, omit the search
text. To review how one decision changed, include its earlier revisions.

```sh
hivemind recall --scope project:billing --kind decision --latest --since 7d --limit 3
hivemind recall --scope project:billing --about deploy:billing --latest --history
```

| Goal | Recall options | Order |
|---|---|---|
| Find relevant active claims | Default | Relevance |
| Read the newest active matches | `--latest` | Newest first |
| Follow a decision from the start | `--timeline` | Oldest first, including history |
| Review recent revisions | `--latest --history` | Newest first, including history |

Recall prints the same compact cards with direct store access and with a
running daemon. Use `--json` for the full structured result.

The time window uses each assertion's original recording time. `--since`
includes its lower bound and `--before` excludes its upper bound. Both accept
a UTC date, UTC timestamp or lookback duration. Cards show current status.
To replay events, including retractions and feedback, use `watch --catch-up` below.
See [MCP examples](docs/setup-mcp.md#recalling-recent-work) for agent calls.

## Follow a teammate's updates on `main`

In one terminal, start a worker watching the project's shared preferences.
The CLI starts the local daemon if needed and prints each change as a JSON line.

```sh
hivemind watch --scope project:demo --kind preference
```

From a second terminal using the same build and store, record a preference.
The first worker receives it as soon as the daemon commits the write. Save
the receipt's claim ID to inspect its history later.

```sh
CLAIM_ID=$(hivemind --json remember "Use UTC for scheduled jobs" \
  --kind preference --scope project:demo | jq -r .claim)
```

For a script or a worker returning after a break, use `--catch-up`. It reads
from offset zero or a saved `--from`, handles empty filtered pages, and exits
at the log end observed when it connected. Use `--claim` with a receipt's
claim ID to see just that claim's events, including feedback and invalidation.

```sh
hivemind watch --catch-up --scope project:demo --kind preference
hivemind watch --catch-up --claim "$CLAIM_ID" --json
```

With `--json`, each line is a page. After processing it, save `store_id`
and `next_offset` to [resume with the same filters](docs/operations.md#catch-up-and-resume).
In a [100,000-claim benchmark](docs/performance.md#catching-up-on-filtered-changes),
reading one project's 1,262 facts through `watch_changes` took 77 ms,
down from 337 ms on the same log.

To run a shared server with persistent credentials, use
`hivemind serve --managed-credentials --root ./hive-server`. Workers can use
the same `watch` command with `--remote https://memory.example --tenant default`
and their machine OAuth credentials. MCP clients call `watch_changes`.
See the [server setup](docs/operations.md#starting-with-managed-credentials),
[cursor contract](docs/operations.md#watching-durable-changes), and
[coordination goals](docs/01-problem-and-goals.md#coordination-and-agent-outcome-targets).

## Status and measurements

On a warm store with 100,000 synthetic claims, the local daemon returned
newest-first results in **0.324 ms at the median**, down from 2.460 ms.
[See all seven time-ordered workloads and their limits](docs/performance.md#newest-and-oldest-claims).

On `main`, an exact-subject lookup in a warm 100k-claim store took 5.12 µs
at p95 in the engine. A client asking the local daemon for the same subject
with the default card expansion took 0.140 ms at p95, down from 2.755 ms on
v0.2.0. [Workloads, baselines and reproduction](docs/performance.md#looking-up-a-known-subject-or-claim)

Native downloads: [v0.2.0](https://github.com/mingley/hivemind/releases/tag/v0.2.0)
for Apple Silicon / Intel Macs and Linux x86-64 / ARM64. See the
[quickstart](docs/quickstart.md) to install, run a one-minute test, and connect
Codex or Claude Code without compiling Rust.

Release-build measurements on Linux/x86_64, 100k synthetic claims across
20 scopes, lexical-only:

| Operation | p95 |
|---|---|
| Recall within one scope | 1.10 ms |
| Recall across scopes | 8.29 ms |
| Expand full claim by id | 0.154 ms |
| Write acknowledged after fsync | 3.07 ms |

Replay-only RSS is **117.0 MiB at 100k** and **882.2 MiB at 1M**; replay takes
2.26 s / 23.99 s. At 20k, same-host scoped recall improved ~1.9× and global
recall ~2.9×; 100k replay memory fell ~44%. The original 50 MB laptop goal
remains unmet at 100k. The supported deployment envelope is explicit:
default 100k admission cap, at least 512 MiB provisioned per active store plus
request/backup overhead. [Full methodology and operating limits](docs/performance.md).

CI gates formatting, Clippy, workspace tests, 100k latency/RSS budgets,
1,000-cycle SIGKILL survival, and LazyFS cache-loss tests. Every native release
archive is extracted and smoke-tested for remember/recall, verify,
backup/restore, and daemon sharing before publication.

## Residual risks

Honest gaps — none of these are presented as “fully production certified”:

| Risk | Status |
|---|---|
| **Multi-node HA** | Explicit NON-goal. One node + restore from complete log/manifest/blob backups ([operations.md](docs/operations.md)). No leader election / multi-region active-active. |
| **IdP / DCR** | Shared OAuth 2.1 AS is in-process (PKCE + client_credentials + refresh_token + RFC 7591 DCR, short access TTL, separated secrets). DCR clients persist under `{HIVEMIND_ROOT}/oauth/dcr_clients.json`; refresh handles under `{HIVEMIND_ROOT}/oauth/refresh_tokens.json`. DCR is disabled by default; enabling it still requires bootstrap admin registration/approval. Server-owned tenant grants deny cross-tenant access. External IdP federation is an explicit **NON-goal** (in-process AS only). |
| **Capacity** | Default admission cap: 100k claims/store; measured replay RSS 117.0 MiB (256 MiB CI benchmark budget). Opt-in 1M: 882.2 MiB / 23.99 s replay. Original 50 MB laptop target remains unmet; see [capacity envelope](docs/operations.md#supported-capacity-and-measured-envelope). |
| **Embeddings default** | **Lexical-only** remains the lean default (F4): no embedder required for remember/recall. Optional Model2Vec via `--features embeddings` + `--embedder model2vec` ([operations.md](docs/operations.md#embeddings-optional-lean-default-is-lexical-only)); hybrid ≥10% win not evidenced in-repo. |
| **F1–F12 research** | Mechanisms for trust, citations, hybrid recall, etc. ship; outcome / attack-efficacy measurements (F1–F12) remain open research, not ship blockers. |
| **Durability CI** | Frame goldens, property tests, 12-cycle `kill -9` smoke plus a 1,000-cycle Linux soak, and a pinned LazyFS drop-unsynced-data job gate CI/release packaging. The LazyFS test includes an unsynced negative control, acknowledged claims/blobs, erasure, and reopen verification ([F13](docs/f13-crash-injection.md)). |

Threat model and secure defaults: [SECURITY.md](SECURITY.md). Operator runbook:
[docs/operations.md](docs/operations.md).

## How it works

- **Storage.** A Rust log, in-memory indexes and a blob store keep full
  evidence available behind compact claim cards.
  [Architecture and decisions](docs/04-architecture-and-decisions.md)
- **Retrieval.** Code-aware BM25 runs by default. Optional vectors support
  hybrid search. Expand a result by ID to inspect provenance, citations
  and trust. Check the current code before acting on a claim.
- **Lifecycle.** Replace an old claim, retract a mistaken one or record when
  it stopped applying. Set conditions on OS, dependency versions and other
  context. [Memory model](docs/03-memory-model.md)
- **Coordination.** Agents share a store through the local daemon or an
  authenticated single-node server. Scopes organize claims. A durable change
  feed, leases and structured handoffs help workers coordinate.

## Documents

| # | Document | Contents |
|---|---|---|
| 01 | [Problem and goals](docs/01-problem-and-goals.md) | Problem, goals, non-goals, provisional targets, definitions, evidence labels |
| 02 | [Landscape](docs/02-landscape.md) | What exists, what it does and doesn't do, and what we take from it |
| 03 | [Memory model](docs/03-memory-model.md) | Logical model, lifecycle operations, trust, scopes, retrieval contract, six worked coding-agent examples |
| 04 | [Architecture and decisions](docs/04-architecture-and-decisions.md) | Decision record, engine design, durability contract, staged path to distribution, risks |
| 05 | [Evaluation plan](docs/05-evaluation-plan.md) | Memory quality, system performance, and cost per successful task, measured together against fair baselines |
| 06 | [Build plan](docs/06-build-plan.md) | Historical M0–M6 milestones, what each proved / didn't, open questions |
| 07 | [Falsification experiments](docs/07-falsification-experiments.md) | Prioritized experiments that could overturn design bets early |
| 08 | [Hippocampal design](docs/08-hippocampal-design.md) | Which ideas from hippocampal research become mechanisms, and how each is tested |
| — | [MCP setup](docs/setup-mcp.md) | Build `hivemind` / `hivemindd`, configure Claude Code, Codex CLI, and Copilot CLI |
| — | [Operations](docs/operations.md) | Run, backup, sync, health/metrics, auth env, release binaries, container |
| — | [SECURITY.md](SECURITY.md) | Shared-service threat model: secrets, TLS proxy contract, tenants, tokens |
| — | [hivebench scenarios](scenarios/README.md) | M2 seed scenarios for offline retrieval and controlled token ledger |
| — | [hivebench ledger](docs/hivebench-ledger.md) | Controlled loop: measured vs estimated token categories |

The [`research/`](research/) directory holds the sourced research reports these
documents build on. Every external claim is labeled **[V]** verified, **[C]**
claim, **[I]** independent, **[Inf]** inference, or **[?]** open, with links and
the date checked (2026-11-10).

## Layout

```text
docs/        design documents (start with 01, then 04); setup-mcp.md; operations.md
research/    sourced research reports, one per thread
scenarios/   M2 seed scenarios for hivebench
crates/
  hivemind-core/     memory model types: claims, events, scopes, applicability, belief, hygiene
  hivemind-engine/   storage engine: log, blobs, projections, BM25, recall
  hivemind/          `hivemind` CLI, `hivemindd` daemon, and `hivemind mcp` stdio shim
  hivebench/         M2 evaluation harness (offline E-R, baselines, token ledger)
```

## License

MIT — see [LICENSE](LICENSE).
