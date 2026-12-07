# Security

Threat model and secure defaults for hivemind's **shared service**
(`hivemind serve`) and notes on the local daemon path. This is not a
guarantee of fitness for every threat; it documents what the software
assumes and enforces today.

## Trust boundaries

| Surface | Trust model |
|---|---|
| Local daemon / `hivemind mcp` (stdio) | Single-user machine. Identity is trust-on-first-use via env (`HIVEMIND_PRINCIPAL` / `_AGENT` / `_SESSION`). Unix socket modes are `0700`/`0600`. |
| Shared HTTP / MCP Streamable / gRPC | Multi-tenant process. Callers present a **bootstrap bearer** or an **OAuth access token**. Write attribution uses the **token subject**, not client-supplied or env principals. |
| TLS | Process speaks **plaintext** HTTP/gRPC. Production MUST terminate TLS at a reverse proxy (or equivalent) and set `HIVEMIND_REQUIRE_TLS=1`. |

Local clients can read citation files in their workspace. Shared service
clients send citation metadata, quotes, or artifact hashes. Shared endpoints
reject requests to open workspace files on the server.

## Secrets (must be distinct)

| Secret | Env / flag | Role |
|---|---|---|
| Bootstrap bearer | `HIVEMIND_TOKEN` / `--token` | Admin/ops bearer; also accepted on protected routes. Principal: `bootstrap`. |
| OAuth client secret | `HIVEMIND_OAUTH_CLIENT_SECRET` / `--oauth-client-secret` | Pre-configured confidential client at `/oauth/token`. DCR may issue additional per-client secrets. |
| Signing key | `HIVEMIND_SIGNING_KEY` / `--signing-key` | HMAC-BLAKE3 key for sealing access tokens. |

With `serve --managed-credentials`, the server generates independent
256-bit secrets and atomically installs them in `<root>/server-credentials.json`
with owner-only permissions. It reuses the file on restart. Keep this file in
the operator's custody. Workers can use tenant-scoped OAuth access tokens.
The same tenant grants and authentication apply to the live change feed.
An authorized tenant member can request its whole log. Scope and kind filters
are delivery preferences. [Managed server setup](docs/operations.md#starting-with-managed-credentials)

`serve` refuses to start if any are empty or if any two are equal. Do **not**
reuse the bootstrap token as the client secret or signing key.

## Authentication and authorization

- **Open:** `/health`, `/readyz`, `/metrics`, `/healthz`, OAuth metadata and
  `/oauth/token` (client authentication is checked by the token endpoint).
- **Admin-only:** `/oauth/authorize`, `/oauth/register`, and tenant backup.
  These require the bootstrap bearer, not an ordinary OAuth access token.
  Registration is disabled by default; enable explicitly with `--enable-dcr`.
- **Protected:** `/v1/tenants…`, `/mcp` — require `Authorization: Bearer …`.
- **OAuth grants:** `client_credentials`, `authorization_code` + PKCE S256, and
  `refresh_token` against the pre-registered confidential client
  (`HIVEMIND_OAUTH_CLIENT_ID`) **and** dynamically registered clients (when
  DCR is enabled).
- **Authorization-code approval requires the bootstrap admin bearer.** There is
  no browser login/consent UI. Ordinary MCP clients should use pre-provisioned
  confidential-client credentials; an admin can approve a PKCE code through
  the API. Public clients cannot obtain approval merely by knowing a client id.
  Token `sub` is the OAuth client id, not an end-user identity.
- **Dynamic Client Registration (RFC 7591):** `POST /oauth/register`
  is disabled by default and requires the bootstrap admin bearer when enabled (rate-limited) and accepts a minimal JSON body (`redirect_uris`,
  `client_name`, `token_endpoint_auth_method`, `grant_types`). Prefer
  `client_secret_basic` / `client_secret_post` (issues `client_secret`) or
  `none` (public). Default grants: `authorization_code` + `refresh_token`.
  Registered clients are persisted under
  `{HIVEMIND_ROOT}/oauth/dcr_clients.json` (override with
  `HIVEMIND_OAUTH_CLIENTS_PATH` / `--oauth-clients-path`); the file holds
  `client_secret` values and should stay mode `0600` on the host. **Kill
  switch:** `--disable-dcr` or `HIVEMIND_DISABLE_DCR=1` makes
  `/oauth/register` return 404 and omits `registration_endpoint` from AS
  metadata (pre-configured client and any clients already on disk still work).
  External IdP federation remains out of scope.
- **Access tokens:** sealed claims (`sub`, `iss`, `exp`, …) with a **short TTL**
  (default 300s, `HIVEMIND_ACCESS_TOKEN_TTL_SECS`).
- **Refresh tokens:** opaque server-side handles issued on `authorization_code`
  (and rotated on `refresh_token`). Default TTL 7 days
  (`HIVEMIND_REFRESH_TOKEN_TTL_SECS`). Handles are persisted under
  `{HIVEMIND_ROOT}/oauth/refresh_tokens.json` (override with
  `HIVEMIND_OAUTH_REFRESH_PATH` / `--oauth-refresh-path`); rewritten atomically
  on issue/rotate so interactive clients survive process restart. Confidential
  clients must present their secret; public DCR clients (`none`) refresh with
  `client_id` only. `client_credentials` stays access-only (re-auth with the
  secret).
- **Rate limits:** in-process token buckets on `/oauth/token` (per IP+`client_id`,
  default 60/min via `HIVEMIND_TOKEN_RATE_PER_MINUTE`), `/oauth/register` (per
  IP, default 10/min via `HIVEMIND_REGISTER_RATE_PER_MINUTE`), and authenticated
  HTTP/MCP/gRPC RPC (per IP+principal, default 600/min via
  `HIVEMIND_RPC_RATE_PER_MINUTE`). Excess → HTTP `429` / gRPC
  `RESOURCE_EXHAUSTED`. Ops probes are exempt. Set a knob to `0` to disable.
- **Principal:** JSON RPC and gRPC overwrite `actor.principal` with the token
  `sub` (or `bootstrap`) and force machine/agent kind, ignoring caller-supplied
  `human: true`. Streamable MCP attributes writes to the authenticated
  request token subject, and binds each transport session to its creating principal. Local stdio MCP still uses env TOFU.

## Tenants

Each tenant is a separate store under `{HIVEMIND_ROOT}/tenants/{id}/`. Tenant
ids are single path components (`[A-Za-z0-9._-]`); path traversal is rejected.
HTTP, MCP and gRPC enforce server-owned tenant grants before opening a store.
The bootstrap bearer is the administrative exception. Without a policy file,
only the configured confidential client can access `HIVEMIND_DEFAULT_TENANT`.
DCR registration does not grant access. Set `HIVEMIND_TENANT_ACCESS_PATH` to a
JSON file such as `{"grants":{"agent-a":["acme"],"agent-b":["other"]}}`.
An explicit file replaces the implicit default grant. Restart after editing;
missing/corrupt policies fail startup. Tenant listing filters to authorized ids.
Backup also requires bootstrap admin because its destination is a server path.
All tenant grants currently allow both reads and writes; read-only roles are
not implemented. HTTP and gRPC share one store registry and taint state.

## Transport (TLS contract)

1. Prefer binding to loopback or a private interface (`--listen 127.0.0.1:8787`).
2. Terminate TLS at nginx/Caddy/Envoy/cloud LB in front of the process.
3. Set `HIVEMIND_PUBLIC_BASE=https://…` so OAuth metadata advertises HTTPS.
4. Set `HIVEMIND_REQUIRE_TLS=1` (or `--require-tls`) so startup **refuses** a
   non-`https://` public base (plaintext-by-mistake guard).
5. In-process rustls listen is not required for this contract; proxies remain
   the supported production terminator.

## Threats considered

| Threat | Mitigation / residual |
|---|---|
| Stolen bootstrap token | Full admin on the shared API until rotated; keep off laptops in prod; rotate independently of signing key. |
| Stolen client secret | Can mint access tokens for that client until rotated (configured or DCR). |
| Stolen signing key | Attacker can forge access tokens; rotate and invalidate by changing the key (existing tokens fail MAC). |
| Client registration abuse | Registration is disabled by default; when enabled it requires bootstrap admin authentication and is rate-limited. New clients have no tenant grants. |
| Unauthorized code issuance | `/oauth/authorize` requires bootstrap admin approval. There is no unauthenticated auto-approval path. |
| DCR client store theft | Persisted registry includes client secrets; protect `{HIVEMIND_ROOT}/oauth/` (file written `0600`). Rotate by deleting the entry / re-registering; no in-product rotation API yet. |
| Refresh token store theft | Persisted handles mint new access tokens until TTL/rotation; protect `{HIVEMIND_ROOT}/oauth/refresh_tokens.json` (`0600`). Delete the file or rotate signing/client secrets to invalidate. |
| Principal spoofing on shared RPC | Blocked: token `sub` overwrites request/env actor. |
| Cross-tenant read/write | Denied by per-principal server-owned grants on HTTP, MCP and gRPC; bootstrap admin can access all tenants. |
| Cleartext on the wire | `REQUIRE_TLS` + reverse-proxy contract; residual if operators skip both. |
| Token replay within TTL | Short access TTL; refresh handles rotate on use (replay of spent refresh fails). Spent handles are removed from the durable store on rotate. |
| Token / RPC / register abuse | Per IP+client / IP / IP+principal rate limits; residual if many source IPs or shared NAT. |
| Poisoned memory as instructions | Trust tiers + quarantine presentation (P0-C); retrieval is evidence, not instructions. |
| Session laundering of untrusted text | In-process **session taint** on `Service`: after `recall`/`show` returns untrusted or tainted claims, the reader key is marked; later `remember` from that key forces `origin=external` so the write stays tainted and `promote` still refuses below corroborated/human. **Keying:** `principal`, plus `session` when set (`principal` + U+001F + `session`). Shared path uses the authenticated token `sub` / bootstrap as principal; local stdio uses `HIVEMIND_PRINCIPAL` (+ optional `HIVEMIND_SESSION`). Distinct sessions under one principal do not cross-contaminate. State is memory-only (cleared on process restart); F12 attack-cut measurement remains separate. |

## Reporting

Report suspected vulnerabilities privately to the repository owner. Do not file
public issues with exploit details until a fix is available.
