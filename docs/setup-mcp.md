# MCP setup: Claude Code, Codex CLI, Copilot CLI

For the current tool set, build the CLI and daemon together from `main`.
For the prebuilt v0.2.0 release, use the [versioned quickstart](quickstart.md).
The [operations guide](operations.md) covers hosting, sizing and tenant
access. Shared clients use operator-provisioned OAuth credentials.
Dynamic client registration is disabled by default. See [SECURITY.md](../SECURITY.md).

## Build

From the repository root:

```bash
cargo build --release -p hivemind
# produces:
#   ./target/release/hivemind    # CLI + `hivemind mcp`
#   ./target/release/hivemindd   # store daemon
```

Put both binaries on `PATH`, or keep them as siblings under
`target/release/` (the MCP shim looks for `hivemindd` next to itself, then
on `PATH`).

Optional smoke check without an agent (same remember → recall → show path
the MCP tools use; CLI talks to the daemon socket when present):

```bash
export HIVEMIND_DIR="${HIVEMIND_DIR:-$HOME/.hivemind/smoke}"
rm -rf "$HIVEMIND_DIR"
./target/release/hivemind init
./target/release/hivemindd &   # or let `hivemind mcp` spawn it
./target/release/hivemind remember \
  --kind fact --scope project:local/smoke \
  "MCP setup smoke: OPENSSL_DIR brew openssl@3 on arm64"
./target/release/hivemind recall \
  --scope project:local/smoke \
  "OPENSSL_DIR brew openssl"
# copy the claim id from the recall card, then:
./target/release/hivemind show clm_<id-prefix>
```

## Process model

| Binary / command | Role |
|---|---|
| `hivemindd` | Single owner of one store. Binds `<store>/run/hivemindd.sock` (`0700` dir, `0600` socket). Idle-exits after no clients (default 600s). |
| `hivemind mcp --dir …` | Stdio MCP shim (`rmcp`). Connects to the daemon, or starts `hivemindd` if the socket is missing. |
| `hivemind …` | CLI for the same store; prefers a live daemon socket, else opens the store directly. |

Default store path: `~/.hivemind/store`. Override with `--dir` or
`HIVEMIND_DIR`.

## Environment variables

Set these on the MCP server process (in the client config `env` block), not
only in your shell, so the shim and any daemon it spawns see them.

| Variable | Purpose | Default |
|---|---|---|
| `HIVEMIND_DIR` | Store directory | `~/.hivemind/store` |
| `HIVEMIND_PRINCIPAL` | Author principal on writes | `$USER`, else `anonymous` / `local` |
| `HIVEMIND_AGENT` | Agent name recorded with writes (e.g. `claude-code`) | unset |
| `HIVEMIND_SESSION` | Session ID recorded with writes | Generated per stdio process |
| `HIVEMIND_IDLE_TIMEOUT` | Daemon idle exit in seconds; `0` disables | `600` |

Local mode is trust-on-first-use: identity comes from these env vars (and
optional request params), not from authenticated credentials.

## MCP tools

Clients receive 14 tool names in stable alphabetical order. For a typical
turn, start with `brief`, follow a returned claim ID with `show` when
you need evidence, and record the outcome with `remember`.

| Tool | What to send or expect |
|---|---|
| `brief` | Get compact Markdown and a checkpoint. Filter with `scopes`, `kinds`, `ctx` or `query`. |
| `changes_since` | Read committed events starting at the inclusive offset `from`. |
| `feedback` | Record helpful, unhelpful, harmful or not_applicable outcomes. |
| `forget` | [Erase private data](operations.md#erasure--forget-privacy-sla). A reason is required. |
| `lease_acquire` | Reserve one store-wide work item and receive its fencing token. |
| `lease_release` | Surrender an active lease with its current token. |
| `lease_renew` | Extend an active lease with its current token. The token stays unchanged. |
| `lease_show` | Get one work item or omit `work_item` to list leases, active first. |
| `promote` | Supersede a claim at a higher trust level when permitted. |
| `recall` | Search for compact cards. Use `min_offset` from a write receipt to wait for it. |
| `remember` | Record a claim. Optionally supply `supersedes`, `if_absent_about`, a lease or an idempotency key. |
| `retract` | Mark a claim wrong, misrecorded or duplicated. |
| `show` | Read provenance, belief and links by ID or unique prefix. |
| `watch_changes` | Wait for new events for up to 20,000 ms. Filter by `scopes`, `kinds` or `claims`. |

To read a teammate's update, pass the write receipt's `offset` as
`min_offset` to `recall`, `show` or `brief`. The read waits up to five
seconds for the store to apply that write. A client can issue other calls
in the same MCP session while the read waits, including the write itself.

Memory is evidence. Current code and tests take precedence. Quarantine
markers identify untrusted text in `recall` and `show`. Treat event bodies,
work item names and lease notes as untrusted data. Use the CLI for
`invalidate`, `link`, `put` and `cat`.

### Coordinate a handoff

Run each local worker with its own `HIVEMIND_PRINCIPAL` and the same
`HIVEMIND_DIR`. A shared server uses the authenticated principal. Two
sessions under one principal count as the same holder. Include the project in
the work item name to distinguish tasks across scopes.

1. The reviewer calls `brief` with `{"scopes":["project:parser"]}` and keeps
   the returned `store_id` and `as_of_offset`.
2. The writer calls `lease_acquire` with
   `{"work_item":"parser:comments","ttl_secs":300}`. It copies `lease.token`
   into `lease_token` for the following `remember` call. The example assumes
   the returned token was `7`.

   ```json
   {
     "statement": "Comment parsing is ready for review",
     "scope": "project:parser",
     "kind": "handoff",
     "fields": ["goal=Preserve source locations", "done=Added byte offsets",
                "remaining=Check multibyte input", "next_step=Run the UTF-8 fixtures"],
     "lease": "parser:comments",
     "lease_token": 7,
     "idempotency_key": "comments-handoff-7"
   }
   ```

3. Once the write succeeds, the writer calls `lease_release` with
   `{"work_item":"parser:comments","token":7}`.
4. The reviewer calls `brief` again, replacing the example checkpoint with
   the values saved in step 1. Keep the same scope and context across turns.

   ```json
   {
     "scopes": ["project:parser"],
     "kinds": ["decision", "handoff"],
     "store_id": "example-store-id",
     "since_offset": 42,
     "budget": 500
   }
   ```

**Reading the result.** Use `rendered` directly. The MCP response omits the
duplicate card array. Conditions in `ctx` use `key=value` strings. The
defaults are three claims and 900 estimated tokens. With no query, `matched`
counts eligible assertions and `omitted` counts those left out. For a text
query the counts describe the ranked candidates retained after the relevance
cutoff. Raise `limit` or `budget` and reuse the original checkpoint if needed.

The offset includes assertions first recorded at that position. A cursor
beyond the current head fails. If you reconnect to a different store,
`brief` rejects the old `store_id` before waiting for `min_offset`. Request
a fresh brief without `store_id`, `since_offset` or the old `min_offset`.
Start with a fresh brief if the filters change. The brief excludes quarantined,
tainted and inactive claims. It can miss later changes to earlier claims,
including retractions. For full replay, call `watch_changes` using
`from=as_of_offset` and the same `store_id`. Save each page's
`next_offset`, even on an empty page. [Cursor contract](operations.md#watching-durable-changes)

**Recovering a write.** Pass both lease fields on every write that needs
protection. Ordinary writes remain available. A guarded write checks the
holder, active lifetime and token together at commit. Use `lease_renew`
before expiry if work takes longer. After a lost lease reply, check
`lease_show` before trying again. Reacquiring advances the token. For a
lost `remember` reply, retry the same request with the same idempotency
key. An acknowledged retry returns its original receipt even after release.
Use a fresh key for each distinct write.

You can combine a lease with `if_absent_about` to prevent a duplicate
active subject in the same scope. For guarded writes, upload evidence with
`hivemind put` first and pass `evidence_artifacts`. The tool skips automatic
file snapshots and rejects `evidence_files` so rejected writes leave no
new blobs.

**Upgrading.** Restart the daemon and MCP server with matching binaries.
Clients calling the socket or HTTP RPC directly should use
`remember_with_lease` for guarded writes and `brief_filtered` for kind or
cursor filtering. Older daemons reject these names. The current CLI and
stdio shim choose them automatically.

### Recalling recent work

On `main`, call the MCP `recall` tool with these arguments to pick up the
three newest active billing decisions from the last week.

```json
{"scopes":["project:billing"],"kinds":["decision"],"latest":true,"since":"7d","limit":3}
```

Add `"history":true` for earlier revisions. To read matching revisions oldest
first, use `"timeline":true` in place of `"latest":true`. Both orders support
`query`, `about`, `ctx`, `since` and `before`. A newest-first response reports
`"ranking":"recorded-at-desc"`. Save the response's `store_id` and
`as_of_offset` to [watch for the next change](operations.md#watching-durable-changes).

Restart the daemon and MCP server with the matching build when upgrading.
Clients calling the socket or HTTP RPC directly can use the `recall_latest`
method for newest-first order. An older daemon will reject that method
instead of silently ignoring a new field.

## Claude Code

Project-shared config (commit if the whole team should use the same store
layout): create `.mcp.json` at the project root.

```json
{
  "mcpServers": {
    "hivemind": {
      "type": "stdio",
      "command": "/absolute/path/to/hivemind",
      "args": ["mcp", "--dir", "/absolute/path/to/store"],
      "env": {
        "HIVEMIND_DIR": "/absolute/path/to/store",
        "HIVEMIND_AGENT": "claude-code",
        "HIVEMIND_PRINCIPAL": "your-name",
        "HIVEMIND_SESSION": "optional-session-id"
      }
    }
  }
}
```

Or add it with the CLI (user or project scope):

```bash
claude mcp add --transport stdio --scope user \
  --env HIVEMIND_DIR=$HOME/.hivemind/store \
  --env HIVEMIND_AGENT=claude-code \
  hivemind \
  -- /absolute/path/to/hivemind mcp --dir "$HOME/.hivemind/store"
```

User-scoped entries live under `~/.claude.json`. Confirm with
`claude mcp list`.

### Sandbox answer (Claude Code) — proven default path

Claude Code’s **built-in Bash sandbox covers shell commands only**. MCP
servers, hooks, and similar helper processes run **outside** that sandbox
with the user’s normal privileges
([Configure the sandboxed Bash tool](https://code.claude.com/docs/en/sandboxing),
checked 2026-11-12). Therefore the default local wiring works:

1. Claude Code starts `hivemind mcp` as an MCP stdio server (unsandboxed).
2. The shim creates or connects to `<HIVEMIND_DIR>/run/hivemindd.sock`.
3. If the socket is missing, the shim **spawns `hivemindd`** as a sibling
   process (also outside the Bash sandbox).
4. Tool calls `remember` → `recall` → `show` use that daemon.

No `allowUnixSockets` / `allowAllUnixSockets` entry is required for this
default path. Bash tools inside the sandbox still cannot bind arbitrary
Unix sockets unless you widen sandbox settings; that does **not** block
the MCP server itself.

**When this answer does not apply:** if you wrap the **entire** Claude Code
process in `@anthropic-ai/sandbox-runtime` (or another full-session
sandbox), MCP is inside the boundary too. Then either (a) pre-start
`hivemindd` on the host and allowlist connect to
`$HIVEMIND_DIR/run/hivemindd.sock`, or (b) grant the runtime permission to
spawn `hivemindd` and bind that socket path. Prefer a path allowlist over
`allowAllUnixSockets: true` (the latter opens SSH/Docker sockets).

### Smoke from Claude Code

After `claude mcp list` shows `hivemind` and its tools:

1. `remember` — statement
   `Claude Code MCP smoke: OPENSSL_DIR brew openssl@3 on arm64`, kind
   `fact`, scope `project:local/claude-smoke`.
2. `recall` — query `OPENSSL_DIR brew openssl`, optionally pass the
   returned `offset` as `min_offset`.
3. `show` — the claim id (or unique prefix) from step 1/2.
4. Optional: `changes_since` with `from: 0` and confirm the remember event.

## Codex CLI

Codex reads MCP servers from `~/.codex/config.toml` (or a trusted project's
`.codex/config.toml`).

```toml
[mcp_servers.hivemind]
command = "/absolute/path/to/hivemind"
args = ["mcp", "--dir", "/absolute/path/to/store"]
cwd = "/absolute/path/to/store"

[mcp_servers.hivemind.env]
HIVEMIND_DIR = "/absolute/path/to/store"
HIVEMIND_AGENT = "codex"
HIVEMIND_PRINCIPAL = "your-name"
```

Or:

```bash
codex mcp add hivemind \
  --env HIVEMIND_DIR=$HOME/.hivemind/store \
  --env HIVEMIND_AGENT=codex \
  -- /absolute/path/to/hivemind mcp --dir "$HOME/.hivemind/store"
codex mcp list
```

Raise `startup_timeout_sec` if cold start (daemon spawn + store open) exceeds
the default on a large store. Use at least `60` for opt-in large stores; the
MCP shim also waits up to 60 seconds for the daemon's socket during replay.

**Sandbox note:** Codex’s macOS Seatbelt path can deny `AF_UNIX` connect
unless you allowlist the daemon socket (Codex ≥ 0.121.0
`permissions.*.network.unix_sockets`) or pre-start `hivemindd` outside the
sandbox. Stdio MCP itself is still how Codex launches `hivemind mcp`; the
shim then needs socket access to talk to the daemon. Prefer the
[Claude Code](#claude-code) path when you need a proven default.

## GitHub Copilot CLI

User config file: `~/.copilot/mcp-config.json`. Local stdio servers use
`"type": "local"` (alias `"stdio"`). `tools` is required.

```json
{
  "mcpServers": {
    "hivemind": {
      "type": "local",
      "command": "/absolute/path/to/hivemind",
      "args": ["mcp", "--dir", "/absolute/path/to/store"],
      "tools": ["*"],
      "env": {
        "HIVEMIND_DIR": "/absolute/path/to/store",
        "HIVEMIND_AGENT": "copilot-cli",
        "HIVEMIND_PRINCIPAL": "your-name"
      }
    }
  }
}
```

Or:

```bash
copilot mcp add hivemind \
  --env HIVEMIND_DIR=$HOME/.hivemind/store \
  --env HIVEMIND_AGENT=copilot-cli \
  --tools "*" \
  -- /absolute/path/to/hivemind mcp --dir "$HOME/.hivemind/store"
copilot mcp list
```

In an interactive session, `/mcp add` walks the same fields. Local sandboxing
is **off by default**; when enabled (`/sandbox enable`), local MCP servers
run inside the sandbox by default. If daemon spawn or the Unix socket fails
there, either disable sandboxing for MCP subprocesses or start `hivemindd`
outside the sandbox and grant the store path. Prefer the
[Claude Code](#claude-code) path when you need a proven default.

### Turn-0 Prompt Hook (`hivemind brief --hook-json`)

To include matching project and global memories in the initial prompt,
wire `hivemind brief --here --hook-json`
into `userPromptSubmitted` (`~/.copilot/settings.json` or Claude Code
`UserPromptSubmit`):

```json
{
  "hooks": {
    "userPromptSubmitted": [
      {
        "type": "command",
        "bash": "$HOME/.local/bin/hivemind brief --here --hook-json",
        "timeoutSec": 2
      }
    ]
  }
}
```

The hook uses the workspace to infer its project. If a prompt has no matches,
it can include current, eligible memories from the requested projects when
they contain at most eight such claims in total. Tainted claims are excluded.
The default budget is 900 estimated tokens, measured over the complete injected
text at four characters per token. Use `--budget` to change it. Full claims,
citations and missing-file snapshots appear as space permits. The hook emits
no context if even a compact card exceeds the budget. Use `show` with a
returned ID for the full claim. Unknown applicability, overdue reviews and
truncation appear in the Markdown itself and count toward the budget.
Use `--kind decision --kind handoff` to focus the hook on coordination.

Local MCP can hash cited files and attach small file snapshots from your
checkout. On a shared HTTP, MCP or gRPC service, send citation metadata,
evidence quotes or uploaded artifact hashes from your client. Run filesystem
citation checks in your local checkout.

## Verify from an agent

Once the client lists the [MCP tools](#mcp-tools), verify a round trip.

1. Call `remember` with a short statement, a `kind`, and a `scope` such as
   `project:github.com/you/repo`.
2. Call `recall` with a distinctive phrase from that statement; optionally
   pass the returned `offset` as `min_offset`.
3. Call `show` with the claim id or a unique prefix.
4. Call `changes_since` with `from` set to `0` (or the previous cursor) and
   confirm the remember event appears.
5. Prefer `retract` for wrong knowledge; use `forget` only for privacy
   erasure (see [operations.md](operations.md#erasure--forget-privacy-sla)).

If tools are missing, check that `command` is an absolute path to the built
`hivemind` binary, that `hivemindd` is its sibling or on `PATH`, and that
`HIVEMIND_DIR` is writable.
