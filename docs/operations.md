# Operations

Operator guide for running hivemind as a local daemon or shared HTTP/gRPC
service. **Ops surfaces** (health probes, metrics, release packaging, container
image) are in place. For product-level residual risks (HA, external IdP, RSS,
F1–F12, LazyFS CI), see the
[README residual risks](../README.md#residual-risks) — this runbook does not
claim multi-node HA or legal certification.

## Modes

| Mode | Command | Persist | Auth |
|---|---|---|---|
| Local daemon | `hivemindd` or `hivemind daemon` | `HIVEMIND_DIR` (default `~/.hivemind/store`) | Unix socket modes only (`0700`/`0600`) |
| Local MCP shim | `hivemind mcp` | same store via daemon | same; see [setup-mcp.md](setup-mcp.md) |
| Shared service | `hivemind serve` | `HIVEMIND_ROOT/tenants/<id>/` | Bearer bootstrap token or OAuth 2.1 |

## Environment variables

### Logging / observability

| Variable | Purpose | Default |
|---|---|---|
| `RUST_LOG` | `tracing` filter (`info`, `hivemind=debug`, …) | `info` |
| `HIVEMIND_LOG_FORMAT` | `json` / `true` / `1` for JSON logs on stderr; otherwise plain text | unset (plain) |

Daemon, `hivemind serve`, and gRPC all call the same tracing init.

### Local daemon / CLI / MCP

| Variable | Purpose | Default |
|---|---|---|
| `HIVEMIND_DIR` | Store directory | `~/.hivemind/store` |
| `HIVEMIND_IDLE_TIMEOUT` | Daemon idle exit seconds; `0` disables | `600` |
| `HIVEMIND_MCP_HTTP` | Optional loopback Streamable HTTP `/mcp` + `/rpc` bind (e.g. `127.0.0.1:8787`) for SSH-tunneled dev environments | unset |
| `HIVEMIND_MCP_HTTP_TOKEN_FILE` | `0600` bearer token file for `HIVEMIND_MCP_HTTP` | `<HIVEMIND_DIR>/mcp-http.token` |
| `HIVEMIND_EVENT_CODEC` | Codec for **new** log appends: `json` / `1` (default) or `postcard` / `2` | `json` |
| `HIVEMIND_PRINCIPAL` | Author principal on writes | `$USER` / `anonymous` |
| `HIVEMIND_AGENT` | Agent name on writes | unset |
| `HIVEMIND_SESSION` | Session id on writes | unset |
| `HIVEMIND_WORKSPACE` | Workspace root for citation checks (CLI) | cwd |
| `HIVEMIND_EMBEDDER` | Optional embedder: `none` / `hash` / `model2vec` | `none` (lexical-only) |
| `HIVEMIND_EMBEDDER_MODEL` | Model dir (or Hub id with `embeddings-hf`) for `model2vec` | unset |
| `HIVEMIND_EMBEDDER_DIMS` | Dims for `hash` embedder | `384` |
| `HIVEMIND_EMBEDDER_REVISION` | Optional embedding-space revision label | unset |

### Event codec

Each event payload starts with a codec tag. Readers keep every codec they have
ever written, so a single log may contain mixed codecs:

| Tag | Name | Role |
|---|---|---|
| `1` | `JSON_V1` | Default. `serde_json` of the event (human-readable). |
| `2` | `POSTCARD_V1` | Compact postcard wire of the same logical event. |

Select the write codec with `HIVEMIND_EVENT_CODEC` (daemon, CLI local open,
`hivemind serve` / gRPC tenant open) or `Options.event_codec` in process:

```bash
# default — readable JSON frames
hivemindd

# compact postcard for new appends (existing JSON events still replay)
HIVEMIND_EVENT_CODEC=postcard hivemindd
```

Changing the codec does **not** rewrite history. Replay / `verify` accept both
tags in one store. Golden fixtures:
`crates/hivemind-engine/tests/fixtures/codec/json_v1_claim_asserted.bin` and
`postcard_v1_claim_asserted.bin`.

### Shared service (`hivemind serve`)

Choose `--managed-credentials` or supply all three secrets below.

| Variable | Purpose | Default |
|---|---|---|
| `HIVEMIND_ROOT` | Multi-tenant root (`tenants/<id>/`) | `~/.hivemind` |
| `HIVEMIND_TOKEN` | Bootstrap / admin bearer | — |
| `HIVEMIND_OAUTH_CLIENT_SECRET` | OAuth confidential client secret | — |
| `HIVEMIND_SIGNING_KEY` | Access-token HMAC signing key | — |
| `HIVEMIND_DEFAULT_TENANT` | Tenant behind `/mcp` | `default` |
| `HIVEMIND_PUBLIC_BASE` | Public base URL in OAuth metadata | `http://{listen}` |
| `HIVEMIND_OAUTH_CLIENT_ID` | Pre-registered confidential client id | `hivemind-cli` |
| `HIVEMIND_OAUTH_CLIENTS_PATH` | Persisted RFC 7591 DCR client registry JSON | `{HIVEMIND_ROOT}/oauth/dcr_clients.json` |
| `HIVEMIND_OAUTH_REFRESH_PATH` | Persisted OAuth refresh-token handle store JSON | `{HIVEMIND_ROOT}/oauth/refresh_tokens.json` |
| `HIVEMIND_ACCESS_TOKEN_TTL_SECS` | Access-token lifetime (short TTL) | `300` |
| `HIVEMIND_REFRESH_TOKEN_TTL_SECS` | Refresh-token lifetime (`authorization_code` / `refresh_token`) | `604800` (7d) |
| `HIVEMIND_TOKEN_RATE_PER_MINUTE` | Sustained `/oauth/token` rate per client IP+`client_id` (`0` disables) | `60` |
| `HIVEMIND_REGISTER_RATE_PER_MINUTE` | Sustained `/oauth/register` rate per client IP (`0` disables) | `10` |
| `HIVEMIND_RPC_RATE_PER_MINUTE` | Sustained authenticated HTTP/MCP/gRPC RPC rate per IP+principal (`0` disables) | `600` |
| `HIVEMIND_REQUIRE_TLS` | `1`/`true`/`yes` — refuse start unless `PUBLIC_BASE` is `https://` | unset |
| `HIVEMIND_ENABLE_DCR` | `true` enables admin-authenticated RFC 7591 registration | `false` |
| `HIVEMIND_TENANT_ACCESS_PATH` | Server-owned tenant grants JSON, loaded at startup | configured client → default tenant only |
| `HIVEMIND_MAX_CLAIMS` | Positive admission limit per store (includes audit tombstones) | `100000` |
| `HIVEMIND_DISABLE_DCR` | `1`/`true`/`yes`/`on` — disable RFC 7591 `/oauth/register` | unset (DCR remains off unless explicitly enabled) |
| `HIVEMIND_GRPC_LISTEN` | gRPC listen address | same host as HTTP, port `8788` |

Flags: `--listen` (default `127.0.0.1:8787`), `--no-grpc`, `--token`,
`--oauth-client-secret`, `--signing-key`, `--oauth-clients-path`,
`--oauth-refresh-path`, `--access-token-ttl-secs`, `--refresh-token-ttl-secs`,
`--token-rate-per-minute`, `--register-rate-per-minute`,
`--rpc-rate-per-minute`, `--require-tls`, `--enable-dcr`, `--disable-dcr`,
`--tenant-access-path`, `--root`, plus the
embedder flags below.

**Rate limits:** in-process token buckets. Excess `/oauth/token`,
`/oauth/register`, or authenticated RPC returns HTTP `429` with `Retry-After`
(gRPC: `RESOURCE_EXHAUSTED`). `/health`, `/readyz`, `/metrics`, and `/healthz`
are not rate-limited.

**OAuth tokens:** `client_credentials` returns a short-lived access token only
(machine agents re-auth with the client secret). Interactive
`authorization_code` + PKCE also returns a `refresh_token`; confidential
clients (and public DCR clients with `token_endpoint_auth_method=none`)
exchange it via `grant_type=refresh_token` (refresh rotates). Refresh handles
load from `HIVEMIND_OAUTH_REFRESH_PATH` (default
`{HIVEMIND_ROOT}/oauth/refresh_tokens.json`) on startup and are rewritten
atomically on issue/rotate so they survive process restart. See
[SECURITY.md](../SECURITY.md).

**Dynamic Client Registration (RFC 7591):** disabled by default. Enable with
`--enable-dcr` / `HIVEMIND_ENABLE_DCR=true`; registration then requires the
bootstrap admin bearer and is rate-limited. Minimal JSON body: `redirect_uris`, `client_name`,
`token_endpoint_auth_method` (`client_secret_basic` preferred, or `none` for
public MCP clients), `grant_types` (default `authorization_code` +
`refresh_token`). Response includes `client_id` and `client_secret` when
confidential. AS metadata advertises `registration_endpoint` when DCR is on.
Clients are loaded on startup from
`HIVEMIND_OAUTH_CLIENTS_PATH` (default `{HIVEMIND_ROOT}/oauth/dcr_clients.json`)
and rewritten atomically (temp + rename) after each successful register so the
same `client_id` / secret work across process restarts. The file contains
secrets — keep the data root private. The configured
`HIVEMIND_OAUTH_CLIENT_ID` / secret remain valid alongside DCR. **Production
lock-down:** `--disable-dcr` or `HIVEMIND_DISABLE_DCR=1` makes
`/oauth/register` return 404 and omits `registration_endpoint` (pre-configured
client and any clients already on disk still work). `/oauth/authorize`
requires bootstrap admin approval; token `sub` is the OAuth client_id — see
[SECURITY.md](../SECURITY.md).

**TLS:** `hivemind serve` speaks plaintext HTTP/gRPC. Production MUST terminate
TLS at a reverse proxy (or equivalent), set
`HIVEMIND_PUBLIC_BASE=https://…`, and set `HIVEMIND_REQUIRE_TLS=1`. See
[SECURITY.md](../SECURITY.md).

## Health and metrics (HTTP)

Open (no auth). `/health` is the stable liveness probe; `/readyz` and
`/metrics` are additive. `/healthz` is an optional alias of `/health` only
(not a rename).

| Path | Role |
|---|---|
| `GET /health` | Liveness — process is up |
| `GET /readyz` | Readiness — default tenant store is open; returns `next_offset` |
| `GET /metrics` | Prometheus text (`hivemind_*` counters / histograms / gauges) |
| `GET /healthz` | Optional alias of `/health` |

Example metrics:

- `hivemind_http_requests_total{method,path,status}`
- `hivemind_http_request_duration_seconds{method,path}` (histogram)
- `hivemind_remember_total` / `hivemind_recall_total`
- `hivemind_log_offset{tenant}` — next append offset for open stores

```bash
curl -sS "http://127.0.0.1:8787/health"
curl -sS "http://127.0.0.1:8787/readyz"
curl -sS "http://127.0.0.1:8787/metrics"
```

## Starting with managed credentials

On `main`, start an authenticated server in the foreground with one command.
The HTTP endpoint binds to `127.0.0.1:8787` and gRPC to `127.0.0.1:8788`.

```sh
hivemind serve --managed-credentials --root ./hive-server
```

First startup creates `./hive-server/server-credentials.json` with mode
`0600`. Reusing the root preserves the credentials and tenant memories.
The file contains the bootstrap admin bearer, the OAuth client secret, and
the access-token signing key. Keep this operator file private and back it up
separately from tenant backups. The default machine client, `hivemind-cli`,
can access the `default` tenant.

To try a worker from a second shell on the server, read its OAuth client
secret. The worker obtains a short-lived access token and renews it when it
expires.

```sh
export HIVEMIND_OAUTH_CLIENT_SECRET="$(jq -er .oauth_client_secret ./hive-server/server-credentials.json)"
hivemind watch --remote http://127.0.0.1:8787 --tenant default
```

For workers on another machine, put the server behind a TLS reverse proxy,
set `HIVEMIND_PUBLIC_BASE` to its HTTPS URL and `HIVEMIND_REQUIRE_TLS=1`,
and provision each worker with a client ID and secret for its tenant.
`HIVEMIND_OAUTH_CLIENT_ID` defaults to `hivemind-cli`. A worker can also
supply an access token in `HIVEMIND_TOKEN`, which takes precedence. The CLI
supports SSH-tunneled loopback HTTP. [Access policy and TLS](../SECURITY.md)

## Running with operator-supplied secrets

```bash
export HIVEMIND_TOKEN="$(openssl rand -hex 32)"
export HIVEMIND_OAUTH_CLIENT_SECRET="$(openssl rand -hex 32)"
export HIVEMIND_SIGNING_KEY="$(openssl rand -hex 32)"
export HIVEMIND_ROOT="$HOME/.hivemind"
cargo build --release -p hivemind
./target/release/hivemind serve --listen 127.0.0.1:8787 --root "$HIVEMIND_ROOT"
# production-ish:
# export HIVEMIND_PUBLIC_BASE=https://memory.example
# export HIVEMIND_REQUIRE_TLS=1
# optional JSON logs:
# HIVEMIND_LOG_FORMAT=json RUST_LOG=info ./target/release/hivemind serve ...
```

Authenticate JSON API / MCP with `Authorization: Bearer $HIVEMIND_TOKEN`, or
obtain an OAuth access token via `/oauth/token` using the configured
`HIVEMIND_OAUTH_CLIENT_SECRET` or a client from `POST /oauth/register`
(client credentials; auth code + PKCE with refresh; or `refresh_token`
grant). Access tokens are short-TTL; refresh tokens last until
`HIVEMIND_REFRESH_TOKEN_TTL_SECS` and rotate on use. Shared-path write
attribution uses the token subject, not env TOFU. See
[SECURITY.md](../SECURITY.md) and [setup-mcp.md](setup-mcp.md).

## Preview an import

From the `main` build, use `--dry-run` to check a file, or pass `-` to read
from stdin. The preview validates each record in turn without creating or
opening a store. It works even while a daemon owns the destination.

```sh
demo=$(mktemp -d)
printf '%s\n' '{"scope":"project:parser","subject":"comments","fact":"Offsets count bytes"}' \
  > "$demo/notes.jsonl"
hivemind --dir "$demo/store" --json import "$demo/notes.jsonl" --dry-run
hivemind --dir "$demo/store" --json import "$demo/notes.jsonl"
hivemind --dir "$demo/store" export --format markdown | hivemind --json import --format markdown --dry-run -
```

The two previews each report `{"dry_run":true,"would_import":1}`. Real
imports return `imported` and `claims` in JSON. Copilot JSONL uses one
object per line with `scope` and `fact`. Optional fields include `subject`,
`reason` and `citations`. Markdown follows the output of `export` with a
`##` heading per fact. Import only material suitable for repository facts.
Exchange formats omit history and some metadata. Use a full backup for
restores.

For real imports and exports, stop the local daemon or target a different
store. An import holds the validated claims in memory until the entire
input passes. An invalid record identifies the line or section and leaves
earlier records unwritten. Each subsequent write commits independently.
Capacity or I/O failures can leave a partial import. Check the reported
count and the destination before resuming to avoid duplicates. A dry run
cannot check free space, remaining capacity or write access.

## Backup and sync

**Complete store backup** (log segments, MANIFEST, and every live artifact blob):

Destinations must be absent or empty and outside the source store. Backup holds
writers/erasure, validates artifact hashes, fsyncs a staging copy, then publishes
it with a directory rename. A missing blob or I/O error fails the backup.
OAuth registries and tenant grant configuration live outside tenant stores;
back them up separately with restricted access if restoring the whole service.

```bash
# single-store layout
hivemind backup /path/to/backup-dir --dir "$HIVEMIND_DIR"

# multi-tenant
hivemind backup /path/to/backup-dir --tenant acme --root "$HIVEMIND_ROOT"
# or HTTP (auth required):
curl -X POST -H "Authorization: Bearer $HIVEMIND_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"dest":"/path/to/backup-dir"}' \
  "http://127.0.0.1:8787/v1/tenants/acme/backup"
```

### Watching durable changes

Use `hivemind watch` locally or pass `--remote URL --tenant NAME` to watch a
shared server. Combine `--scope project:demo`, `--kind preference`, and
`--claim ID` to narrow the feed. Omit the filters to receive all tenant
events, including leases. The tenant grant controls access.

| Task | Command | First offset |
|---|---|---|
| Follow new commits continuously | `hivemind watch` | Current log end |
| Poll one page immediately | `hivemind watch --once --wait-ms 0 --from 0` | 0 |
| Read the backlog and exit | `hivemind watch --catch-up` | 0 |

Use a full claim ID for a saved watch. A unique prefix can become ambiguous
as the store grows. The primary claim is the asserted or updated claim, or
the source of a link. A replacement has its own ID. To follow replacements,
watch the scope and kind, then refresh your recall query. A promotion creates
an assertion in the destination scope. Watch the whole tenant to track
moves across scopes.

#### Catch up and resume

This example uses a temporary store, a current build from `main`, and `jq`.
The second read prints only the change made after the first read.

```sh
demo=$(mktemp -d)
hivemind --dir "$demo/store" remember "Use UTC for scheduled jobs" --kind preference --scope project:demo
hivemind --dir "$demo/store" watch --catch-up --scope project:demo --json > "$demo/pages.jsonl"
jq -c '.events[]' "$demo/pages.jsonl"

# Save the last cursor after processing every page successfully.
store_id=$(tail -n 1 "$demo/pages.jsonl" | jq -r .store_id)
cursor=$(tail -n 1 "$demo/pages.jsonl" | jq -r .next_offset)
hivemind --dir "$demo/store" remember "Log retry counts" --kind preference --scope project:demo
hivemind --dir "$demo/store" watch --catch-up --scope project:demo \
  --store-id "$store_id" --from "$cursor" --json
```

`--limit` controls events **per page**. Catch-up requests pages without
waiting and continues across empty pages. Each run stops at the exclusive
offset returned by the initial `hello`. If another writer appends during
the run, the last page can report a larger `head_offset`. Resume from
`next_offset` to pick up those later writes. Use the same store, tenant
and filters when resuming. For a live stream after catch-up, omit
`--catch-up` and keep `--from` and `--store-id`.

#### Using the feed APIs

For a program, use MCP or JSON RPC `watch_changes`, gRPC `WatchChanges`, or
`GET /v1/tenants/{tenant}/watch?from=0&wait_ms=20000&scope=project:demo`.
The HTTP GET accepts one each of `scope`, `kind`, and `claim`. The RPCs can
select multiple scopes, kinds and claims. `from` is inclusive. A zero wait polls immediately and the
maximum wait is 20 seconds. The page size defaults to 100 and goes up to 256.
The typed gRPC request starts at offset zero when its scalar `from` is omitted.

- Start at `from=0` for history. To follow new work, get the tenant's `hello`
  and start at its `next_offset`. The CLI does this automatically.
- To keep a worker's context current, start with a scoped `recall` or `brief`.
  Each returns `store_id` and `as_of_offset` together. Start the first watch
  at that `as_of_offset` in that store. This covers updates committed while the
  worker was processing its initial context. Re-run recall when a matching
  change arrives to refresh the current, ranked preferences or learnings.
- Process the page's `events` in order. Persist its `store_id`, `next_offset`
  and your filter together after processing. Send the same `store_id` and
  filters and use `next_offset` as `from` on the next call or after reconnect.
  A replay can re-deliver an event if the worker stops before saving the cursor.
  Use `(store_id, offset)` to deduplicate effects.
- An empty page can advance the cursor past unrelated records. `head_offset`
  is the exclusive durable head observed by that read. If `next_offset` is
  smaller, request the next page immediately. Once caught up, workers can
  wait inside a request until a commit or the deadline. The server coalesces
  notifications and reads events back from the store's log.
- For CLI consumers, `--json` emits one complete page per line and `--once`
  exits after one page. Resume with `--from OFFSET --store-id ID`.
  A mismatched store ID or a future offset returns an error.

A complete backup preserves the store ID. Keep one writable copy of a given
tenant log and reconcile worker checkpoints when restoring to an earlier backup.

The polling API `changes_since` (HTTP `/changes`) also returns a safe
`next_offset` for positive page sizes. Use the returned cursor after filtered
or partial pages. The `hivemind_log_offset` metric exposes the server's next
append offset for lag monitoring.

### Restoring a backup

Restore: stop writers, copy the **entire backup directory**, including `blobs/`
and `MANIFEST`, into an empty tenant store directory, then open with
`hivemind` / `serve` and run `hivemind verify`. Legacy segment-only backups do
not recover artifact evidence; retain the original blobs separately. Prefer offline
restore; live restore is not supported.

Single-node recovery is restore-from-complete-backup + this runbook (no multi-node failover).
Durability release-gate coverage (kill-9, frame/codec properties, goldens) and
the LazyFS power-loss gap: [f13-crash-injection.md](f13-crash-injection.md).

## Release binaries (CI)

[Download v0.2.0](https://github.com/mingley/hivemind/releases/tag/v0.2.0)
or use the [quickstart installer](quickstart.md). Native archives support
macOS 13+ on Apple Silicon and Intel, and Linux glibc 2.35+ on x86-64 / ARM64.
Each contains `hivemind`, `hivemindd`, `LICENSE`, and binary `SHA256SUMS`.
The release includes archive-level checksums, the installer and quickstart.

`.github/workflows/ci.yml` gates fmt, Clippy, Ubuntu/macOS workspace tests,
default-capacity latency/RSS budgets, 1,000 SIGKILL cycles and LazyFS cache loss.
`.github/workflows/release.yml` requires those checks, then builds four native
packages on Ubuntu 22.04 / macOS 15 runners. Each package is extracted and
smoke-tested for durable memory, recall, verification, backup/restore, and
shared daemon use. Only after every platform succeeds does a `v*` tag publish
all downloads in one GitHub Release. Main pushes run CI; manual release-workflow dispatch builds native artifacts
without publishing. Version tags publish only after all checks and package smokes pass.

Local equivalent:

```bash
cargo build --release --locked -p hivemind
./scripts/smoke-release.sh target/release
```

## Container

The multi-stage `Dockerfile` installs `protobuf-compiler` in the build stage
(required for `crates/hivemind` gRPC stubs, same as CI/release) and ships
stripped `hivemind` / `hivemindd` binaries.

```bash
docker build -t hivemind:local .
docker run --rm -p 8787:8787 -p 8788:8788 \
  -e HIVEMIND_TOKEN="$(openssl rand -hex 32)" \
  -e HIVEMIND_OAUTH_CLIENT_SECRET="$(openssl rand -hex 32)" \
  -e HIVEMIND_SIGNING_KEY="$(openssl rand -hex 32)" \
  -e HIVEMIND_LOG_FORMAT=json \
  -v hivemind-data:/var/lib/hivemind \
  hivemind:local
```

The image entrypoint is `hivemind serve --listen 0.0.0.0:8787 --root /var/lib/hivemind`.
Pass distinct bootstrap / client-secret / signing-key env vars. The image
`HEALTHCHECK` probes `GET /health`. For production behind TLS termination, also
set `HIVEMIND_PUBLIC_BASE=https://…`, `HIVEMIND_REQUIRE_TLS=1`, and consider
`HIVEMIND_DISABLE_DCR=1` if agents use only the pre-configured client. Override
with e.g. `docker run … hivemind:local daemon` for a single-store daemon
(publish no HTTP ports in that case; use a volume for `HIVEMIND_DIR`).

## Embeddings (optional; lean default is lexical-only)

**Default:** no embedder. `remember` / `recall` use code-aware BM25 only.
Vectors are not required, not downloaded, and not indexed. This matches the
F4 lean-default decision in [07](07-falsification-experiments.md) (hybrid has
not shown a ≥10% online win in-repo, so embeddings stay optional).

| Mode | How to enable | Notes |
|---|---|---|
| Lexical-only (default) | unset / `--embedder none` | Idle RSS target without a model: ≤50 MB ([01](01-problem-and-goals.md)) |
| `hash` | `--embedder hash` | Deterministic bag-of-hashes for tests / dry-runs only — **not** for production quality |
| `model2vec` | build with `--features embeddings`, then `--embedder model2vec --embedder-model <dir>` | Static local Model2Vec (e.g. `minishlab/potion-base-8M`); small-model idle RSS budget ≤300 MB ([01](01-problem-and-goals.md), [research/07](../research/07-embeddings-and-local-inference.md)) |

### Install a static model (Model2Vec)

```bash
# Build CLI/daemon with the optional embedder (needs a working C++ toolchain
# for `tokenizers` / `onig`; on some hosts: CXX=g++-13 and a libstdc++.so
# visible to the linker).
cargo build --release -p hivemind --features embeddings

# Download a small static model (example: potion-base-8M) into a local directory,
# then point hivemind at it. With `--features embeddings-hf` you may pass a Hub
# repo id instead of a path.
hivemindd --embedder model2vec --embedder-model /var/lib/hivemind/models/potion-base-8M
# or:
HIVEMIND_EMBEDDER=model2vec \
HIVEMIND_EMBEDDER_MODEL=/var/lib/hivemind/models/potion-base-8M \
  hivemind serve --listen 127.0.0.1:8787 ...
```

Library path: implement [`Embedder`](../crates/hivemind-engine/src/vector.rs) and
call `Store::set_embedder`, or use `build_embedder` / `EmbedderChoice`. Default
builds leave the `embeddings` feature **off**; CI and lean installs stay
lexical-only.

## Erasure / forget (privacy SLA)

`forget` is the only operation that **rewrites history**. It is for privacy,
compliance, or secrets — not for correcting wrong knowledge (use `retract` /
`invalidate` / supersede instead). See [03-memory-model.md](03-memory-model.md)
lifecycle table.

### What forget does

1. Appends an audited `claim_forgotten` tombstone (`claim`, `reason`, actor,
   time, and any exclusively referenced blob hashes).
2. Redacts the original `claim_asserted` log payload by atomic segment replacement to a
   `[forgotten]` stub (statement, evidence, payload, and scope cleared).
3. Removes the claim from lexical / vector projections and entity indexes.
   Forgotten claims are **never** returned by `recall`, including with
   `--history` / `history: true`.
4. Deletes blob files that nothing else still references (content-addressed
   store; physical delete). Crypto-shredding is not used today because blobs
   are not per-key encrypted; delete is the erasure mechanism that matches
   the current blob design.
5. Invalidates projection snapshots so a reopen cannot rebuild from a pack
   that still held the pre-redaction bytes.

### Operator steps

```bash
# Local store / daemon
hivemind forget clm_<id_or_prefix> --reason "GDPR erasure request #123"

# Via MCP (stdio or Streamable HTTP /mcp)
# tool: forget  args: { "id": "clm_…", "reason": "…" }

# Daemon JSON-RPC method name: forget
```

Supply a non-empty `--reason` for the audit record. If cleanup fails or the
reply is lost, repeat `forget` with the same claim ID. Each retry runs cleanup
again and reports any remaining error. Once cleanup succeeds, `--json` shows
`replayed: true` with the original tombstone's `event` and `offset`, even after
a restart or intervening writes. This also works without an idempotency key.
If you use keys, give each erasure its own key. A key already used for another
write causes a conflict before cleanup starts on a new claim.

### SLA

| Guarantee | Bound |
|---|---|
| Online store (this process holds the lock) | Purge of log payload, projections, and exclusive blobs completes in the `forget` call before the receipt is returned. Target: **seconds** for a single claim on a laptop-sized store. |
| After crash mid-forget | Startup resumes tombstoned erasures before accepting work; cleanup failure fails open. Retrying `forget` is idempotent. Cleanup errors are returned, never acknowledged as success. |
| Cold backups / shipped segments | **Not covered** by online forget. Operators must expire or re-forget against restored copies under their backup retention policy. Document retention separately per deployment. |
| Derived copies outside hivemind | Transcripts, agent context windows, and forks are out of band; this SLA covers the hivemind store directory only. |

Legal note: whether physical delete (or future crypto-shredding) meets a given
jurisdiction’s erasure standard is a compliance decision, not a product claim.

### Verify

```bash
hivemind recall "<distinctive secret token>" --history   # expect 0 cards
hivemind show clm_<id>                                   # expect not found
hivemind stats                                           # by_status.forgotten >= 1
hivemind verify                                          # should stay clean after purge
```

## Status framing

Ops packaging (CI gates, release artifacts, `/health` plus `/readyz` `/metrics`,
structured logs, Dockerfile) has landed. **Local MCP:** Claude Code’s default
Bash sandbox leaves MCP outside the boundary — proven wiring and
remember→recall→show smoke live in [setup-mcp.md](setup-mcp.md). Footprint:
post-mitigation RSS at 100k synthetic claims is still ~117 MiB (≤ 50 MB miss;
10k ~16 MiB pass; `./scripts/rss_scale_1m.sh`);
see [README](../README.md#status-and-measurements) /
[06](06-build-plan.md). Erasure (`forget`) and its online SLA are documented
above; backup retention remains an operator policy. Full residual-risk table:
[README](../README.md#residual-risks).


## Tenant grants and migration

This release intentionally removes the previous any-bearer/any-tenant behavior.
Without a policy, the configured OAuth client can only use the default tenant.
For existing teams, create a server-owned file before upgrading:

```json
{"grants":{"hivemind-cli":["default","acme"],"dcr_example":["acme"]}}
```

Set `HIVEMIND_TENANT_ACCESS_PATH=/etc/hivemind/tenant-access.json`, restart,
and keep the file writable only by operators. DCR clients need explicit grants.
The `/mcp` route uses the default tenant; JSON/gRPC select authorized tenants.
The bootstrap bearer alone can request server-path backups or approve OAuth
client registrations/codes. Agents must not receive that admin credential.
This is an admin approval API, not a browser login flow.

## Supported capacity and measured envelope

The default admission cap is **100,000 claims per store**, counting historical
and forgotten rows. Existing data above the cap remains readable; new claim
writes fail clearly. Idempotent retries continue to work at the cap. Set a
positive `HIVEMIND_MAX_CLAIMS` to raise it after sizing the host.

Linux/x86_64 release replay on 2026-11-16 (lexical-only, synthetic 20 scopes,
seed `0x9E3779B97F4A7C15`, warm filesystem; KiB RSS from `ps` converted to MiB):

| Claims | Replay | RSS |
|---|---|---|
| 10,000 | 0.19 s | 15.8 MiB |
| 100,000 | 2.26 s | 117.0 MiB |
| 1,000,000 | 23.99 s | 882.2 MiB |

Reproduce with `cargo run --release --locked -p hivemind-engine --example
rss_harness -- --seed-log --max-rss-mb 2560 10000 100000 1000000`.
`--seed-log` validates/encodes claims directly into the log, bypassing ingest
similarity search; these figures measure replay and footprint, **not write
throughput, concurrency, or end-to-end latency**. Normal harness mode exercises
`remember`. CI enforces a 256 MiB process RSS budget plus recall/write/expansion latency ceilings at 100k (normal write path); see [performance.md](performance.md). Provision at least
512 MiB per active store, plus request/backup/embedding overhead; opt-in 1M
stores need at least 2.5 GiB per active store and tolerate ~24 s replay on this
host. Many tenants multiply these requirements. Payload size and vocabulary
can change memory use; this synthetic benchmark is not an absolute RSS bound.
The original ≤50 MB laptop target remains unmet at 100k. Single-node operation
and offline recovery remain the supported deployment model; no HA guarantee.
