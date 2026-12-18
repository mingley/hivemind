//! `hivemind`: command-line access to a hivemind store.
//!
//! Prefers a running `hivemindd` when present; otherwise opens the store
//! directly. `hivemind mcp` is the stdio MCP shim (M1).

mod server_credentials;
mod watch_cli;

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context as _, Result, anyhow};
use clap::{Args, Parser, Subcommand};
use hivemind_core::applicability::Context;
use hivemind_core::{
    Actor, ActorKind, BlobHash, Citation, ClaimData, ClaimId, ClaimKind, EdgeKind, EvidenceRef,
    Method, Origin, Outcome, Provenance, RetractReason, Scope, Timestamp,
};
use hivemind_engine::{
    BriefRequest, ClaimDetail, DEFAULT_EXPAND_TOP, Query, Recall, Receipt, RecordedWindow,
    Remember, Store, render_card,
};
use serde::Serialize;

#[derive(Parser, Debug)]
#[command(
    name = "hivemind",
    version,
    about = "A collective, durable memory for AI agents"
)]
struct Cli {
    /// Store directory [default: ~/.hivemind/store].
    #[arg(long, env = "HIVEMIND_DIR", global = true)]
    dir: Option<PathBuf>,
    /// Print JSON instead of text.
    #[arg(long, global = true)]
    json: bool,
    /// Principal recorded as the author of writes [default: $USER].
    #[arg(
        long = "as",
        env = "HIVEMIND_PRINCIPAL",
        global = true,
        value_name = "PRINCIPAL"
    )]
    principal: Option<String>,
    /// Agent name recorded with writes, such as claude-code.
    #[arg(long, env = "HIVEMIND_AGENT", global = true)]
    agent: Option<String>,
    /// Session recorded with writes.
    #[arg(long, env = "HIVEMIND_SESSION", global = true)]
    session: Option<String>,
    /// Record writes as made by a human. Not authenticated in local mode.
    #[arg(long, global = true)]
    human: bool,
    /// Skip fsync. For tests and benchmarks only: writes survive a crash of
    /// this process but not power loss.
    #[arg(long, hide = true, global = true)]
    no_fsync: bool,
    #[command(flatten)]
    embedder: hivemind::embedder::EmbedderArgs,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Create the store if needed and print its identity.
    Init,
    /// Record a claim.
    Remember(RememberArgs),
    /// Search memories; prints compact cards.
    Recall(RecallArgs),
    /// Emit a token-budgeted, taint-free Turn-0 ambient memory briefing (supports --hook-json).
    Brief(BriefArgs),
    /// Show one claim in full: provenance, lifecycle, belief, and links.
    Show(ShowArgs),
    /// Mark a claim as wrong, misrecorded, or a duplicate.
    Retract(RetractArgs),
    /// Erase a claim for privacy/compliance (purges payload and exclusive blobs).
    Forget(ForgetArgs),
    /// Record that a claim stopped being true.
    Invalidate(InvalidateArgs),
    /// Relate two claims.
    Link(LinkArgs),
    /// Report how a claim worked out.
    Feedback(FeedbackArgs),
    /// Acquire, renew, release, or list leases with fencing tokens.
    #[command(subcommand)]
    Lease(LeaseCmd),
    /// Import Copilot JSONL or Markdown memories.
    ///
    /// All records are validated before the first write. A disk or capacity
    /// error can leave earlier records in the store.
    Import(ImportArgs),
    /// Export memories as Copilot JSONL or markdown.
    Export(ExportArgs),
    /// Store a file (or `-` for stdin) as an artifact and print its hash.
    Put(PutArgs),
    /// Print an artifact's bytes.
    Cat {
        /// Artifact hash, as printed by `put`.
        hash: BlobHash,
    },
    /// Print events from the log as JSON lines (the change feed).
    Log(LogArgs),
    /// Stream changes or catch up and exit with --catch-up. Use --json for resumable pages.
    Watch(watch_cli::WatchArgs),
    /// Print store statistics.
    Stats,
    /// Re-read the log and every blob, checking checksums and references.
    Verify,
    /// Run the MCP stdio shim (finds or starts hivemindd).
    Mcp {
        /// Path to hivemindd [default: sibling of this binary, or PATH].
        #[arg(long)]
        daemon: Option<PathBuf>,
    },
    /// Run the store daemon in the foreground (same as `hivemindd`).
    Daemon(hivemind::daemon::DaemonArgs),
    /// Run the shared HTTP/MCP/gRPC service (tenants + OAuth 2.1).
    Serve(ServeArgs),
    /// Copy durable log segments to a backup directory.
    Backup(BackupArgs),
    /// Append claims in a loop, printing each acknowledged offset (crash testing).
    #[command(hide = true)]
    DebugWriteLoop {
        #[arg(long)]
        count: Option<u64>,
    },
}

#[derive(Args, Debug)]
struct ServeArgs {
    /// JSON principal-to-tenant grants. Without a file, only the configured client can access the default tenant.
    #[arg(long, env = "HIVEMIND_TENANT_ACCESS_PATH")]
    tenant_access_path: Option<PathBuf>,
    /// Enable admin-authenticated client registration (disabled by default).
    #[arg(long, env = "HIVEMIND_ENABLE_DCR", default_value_t = false)]
    enable_dcr: bool,
    /// Root directory holding `tenants/<id>/` partitions [default: ~/.hivemind].
    #[arg(long, env = "HIVEMIND_ROOT")]
    root: Option<PathBuf>,
    /// HTTP listen address (also serves MCP Streamable HTTP at `/mcp`).
    #[arg(long, default_value = "127.0.0.1:8787")]
    listen: String,
    /// Create or reuse private server credentials at <root>/server-credentials.json.
    #[arg(long, conflicts_with_all = ["token", "oauth_client_secret", "signing_key"])]
    managed_credentials: bool,
    /// Bootstrap / admin bearer (must differ from client secret and signing key).
    #[arg(
        long,
        env = "HIVEMIND_TOKEN",
        hide_env_values = true,
        required_unless_present = "managed_credentials"
    )]
    token: Option<String>,
    /// OAuth confidential client secret (must differ from bootstrap and signing key).
    #[arg(
        long,
        env = "HIVEMIND_OAUTH_CLIENT_SECRET",
        hide_env_values = true,
        required_unless_present = "managed_credentials"
    )]
    oauth_client_secret: Option<String>,
    /// HMAC signing key for access tokens (must differ from bootstrap and client secret).
    #[arg(
        long,
        env = "HIVEMIND_SIGNING_KEY",
        hide_env_values = true,
        required_unless_present = "managed_credentials"
    )]
    signing_key: Option<String>,
    /// Tenant partition backing `/mcp`.
    #[arg(long, default_value = "default", env = "HIVEMIND_DEFAULT_TENANT")]
    default_tenant: String,
    /// Public base URL for OAuth metadata [default: http://{listen}].
    #[arg(long, env = "HIVEMIND_PUBLIC_BASE")]
    public_base: Option<String>,
    /// OAuth 2.1 client_id for the pre-registered confidential client.
    #[arg(long, default_value = "hivemind-cli", env = "HIVEMIND_OAUTH_CLIENT_ID")]
    oauth_client_id: String,
    /// Access-token TTL in seconds (short TTL).
    #[arg(
        long,
        default_value_t = hivemind::oauth::DEFAULT_ACCESS_TOKEN_TTL_SECS,
        env = "HIVEMIND_ACCESS_TOKEN_TTL_SECS"
    )]
    access_token_ttl_secs: u64,
    /// Refresh-token TTL in seconds (authorization_code / refresh_token grants).
    #[arg(
        long,
        default_value_t = hivemind::oauth::DEFAULT_REFRESH_TOKEN_TTL_SECS,
        env = "HIVEMIND_REFRESH_TOKEN_TTL_SECS"
    )]
    refresh_token_ttl_secs: u64,
    /// Refuse start unless HIVEMIND_PUBLIC_BASE is https:// (reverse-proxy TLS).
    /// Also honored via `HIVEMIND_REQUIRE_TLS=1|true|yes`.
    #[arg(long, default_value_t = false)]
    require_tls: bool,
    /// gRPC listen address [default: same host as --listen, port 8788].
    #[arg(long, env = "HIVEMIND_GRPC_LISTEN")]
    grpc_listen: Option<String>,
    /// Disable the gRPC listener.
    #[arg(long, default_value_t = false)]
    no_grpc: bool,
    /// `/oauth/token` sustained rate per IP+client_id (0 disables).
    #[arg(
        long,
        default_value_t = hivemind::ratelimit::DEFAULT_TOKEN_RATE_PER_MINUTE,
        env = "HIVEMIND_TOKEN_RATE_PER_MINUTE"
    )]
    token_rate_per_minute: u64,
    /// `/oauth/register` sustained rate per IP (0 disables).
    #[arg(
        long,
        default_value_t = hivemind::ratelimit::DEFAULT_REGISTER_RATE_PER_MINUTE,
        env = "HIVEMIND_REGISTER_RATE_PER_MINUTE"
    )]
    register_rate_per_minute: u64,
    /// Authenticated HTTP/MCP/gRPC RPC sustained rate per IP+principal (0 disables).
    #[arg(
        long,
        default_value_t = hivemind::ratelimit::DEFAULT_RPC_RATE_PER_MINUTE,
        env = "HIVEMIND_RPC_RATE_PER_MINUTE"
    )]
    rpc_rate_per_minute: u64,
    /// Persisted DCR client registry JSON [default: {root}/oauth/dcr_clients.json].
    #[arg(long, env = "HIVEMIND_OAUTH_CLIENTS_PATH")]
    oauth_clients_path: Option<PathBuf>,
    /// Persisted OAuth refresh-token store JSON [default: {root}/oauth/refresh_tokens.json].
    #[arg(long, env = "HIVEMIND_OAUTH_REFRESH_PATH")]
    oauth_refresh_path: Option<PathBuf>,
    /// Disable open RFC 7591 DCR (`/oauth/register` → 404). Also
    /// `HIVEMIND_DISABLE_DCR=1|true|yes|on`. Pre-configured client still works;
    /// clients already on disk remain usable.
    #[arg(long, default_value_t = false)]
    disable_dcr: bool,
    /// Skip fsync (tests only).
    #[arg(long, hide = true)]
    no_fsync: bool,
    #[command(flatten)]
    embedder: hivemind::embedder::EmbedderArgs,
}

#[derive(Args, Debug)]
struct BackupArgs {
    /// Destination directory for shipped segments.
    dest: PathBuf,
    /// Tenant id when using a multi-tenant root (writes under root/tenants/<id>).
    #[arg(long)]
    tenant: Option<String>,
    /// Multi-tenant root [default: ~/.hivemind]. Used with --tenant.
    #[arg(long, env = "HIVEMIND_ROOT")]
    root: Option<PathBuf>,
}

#[derive(Args, Debug)]
struct RememberArgs {
    /// The claim: one or two sentences written for a future reader.
    statement: String,
    /// fact, decision, preference, procedure, solution, warning, question, or handoff.
    #[arg(long, short, default_value = "fact")]
    kind: ClaimKind,
    /// Owning scope, such as project:github.com/acme/api.
    #[arg(long, short)]
    scope: Scope,
    /// Entity the claim is about, such as pkg:cargo/openssl-sys (repeatable).
    #[arg(long = "about", value_name = "ENTITY")]
    about: Vec<String>,
    /// Attach this entity and create only if its scope has no active claim about it.
    /// For file evidence use `put`, then pass --evidence-artifact.
    #[arg(long, value_name = "ENTITY", conflicts_with = "files")]
    if_absent_about: Option<String>,
    /// Require this active lease at commit. For files use put and --evidence-artifact.
    #[arg(
        long,
        value_name = "WORK_ITEM",
        requires = "lease_token",
        conflicts_with = "files"
    )]
    lease: Option<String>,
    /// Fencing token from lease acquire. Stale tokens and other holders are rejected.
    #[arg(long, value_name = "TOKEN", requires = "lease")]
    lease_token: Option<u64>,
    /// Hash of an already stored evidence artifact (repeatable).
    #[arg(long = "evidence-artifact", value_name = "HASH")]
    evidence_artifacts: Vec<BlobHash>,
    /// Condition under which the claim holds, such as os=macos or
    /// dep:cargo/serde=^1.0 (repeatable).
    #[arg(long = "when", value_name = "KEY=VALUE", value_parser = parse_pair)]
    when: Vec<(String, String)>,
    /// Structured field, such as fix='export OPENSSL_DIR=…' (repeatable).
    #[arg(long = "field", value_name = "KEY=VALUE", value_parser = parse_pair)]
    fields: Vec<(String, String)>,
    /// Code citation: path[:start[-end]][@commit] (repeatable).
    #[arg(long = "cite", value_name = "CITATION")]
    cites: Vec<Citation>,
    #[command(flatten)]
    evidence: EvidenceArgs,
    /// Where the content came from: agent, human, tool_output, repo_file, or external.
    #[arg(long, default_value = "agent")]
    origin: Origin,
    /// How the claim was produced [default: agent_authored, or human with --human].
    #[arg(long)]
    method: Option<Method>,
    /// Active claim this one replaces: ID or unique prefix (repeatable).
    #[arg(long = "supersedes", value_name = "CLAIM")]
    supersedes: Vec<String>,
    /// Claim this one was derived from (repeatable).
    #[arg(long = "derived-from", value_name = "CLAIM")]
    derived_from: Vec<String>,
    /// When the claim became true: RFC 3339 or a date.
    #[arg(long, value_name = "TIME")]
    valid_from: Option<String>,
    /// Flag the claim as expired if not confirmed by then: a date or a duration such as 90d.
    #[arg(long, value_name = "TIME")]
    review_by: Option<String>,
    /// Retry key: repeating it returns the original result instead of writing again.
    #[arg(long)]
    idempotency_key: Option<String>,
    /// Hash `--cite` paths under this workspace (fills content_hash for drift checks).
    #[arg(long, value_name = "DIR")]
    workspace: Option<PathBuf>,
}

#[derive(Args, Debug, Default)]
struct EvidenceArgs {
    /// File to store as an artifact and cite as evidence (repeatable).
    #[arg(long = "evidence-file", value_name = "PATH")]
    files: Vec<PathBuf>,
    /// Evidence URL (repeatable).
    #[arg(long = "evidence-url", value_name = "URL")]
    urls: Vec<String>,
    /// Short verbatim evidence, such as one error line (repeatable).
    #[arg(long = "quote", value_name = "TEXT")]
    quotes: Vec<String>,
}

#[derive(Args, Debug, Clone)]
struct ContextArgs {
    /// Context for applicability, such as os=linux or dep:cargo/tokio=1.47.1 (repeatable).
    #[arg(long = "ctx", value_name = "KEY=VALUE", value_parser = parse_pair)]
    ctx: Vec<(String, String)>,
    /// Add this machine's os/arch and dependency versions from lockfiles.
    #[arg(long)]
    here: bool,
    /// Workspace root for lockfile fingerprinting and citation checks [default: cwd].
    #[arg(long, value_name = "DIR")]
    workspace: Option<PathBuf>,
}

#[derive(Args, Debug)]
struct RecallArgs {
    /// What to look for: error text, identifiers, or a question.
    query: Vec<String>,
    /// Scope to search (repeatable) [default: all].
    #[arg(long = "scope")]
    scopes: Vec<Scope>,
    /// Kind to include (repeatable) [default: all].
    #[arg(long = "kind")]
    kinds: Vec<ClaimKind>,
    /// Only claims about this entity (repeatable).
    #[arg(long = "about", value_name = "ENTITY")]
    about: Vec<String>,
    #[command(flatten)]
    context: ContextArgs,
    /// Include superseded, invalidated, and retracted claims.
    #[arg(long)]
    history: bool,
    /// Show matching assertions oldest first, including historical claims.
    #[arg(long)]
    timeline: bool,
    /// Show the newest matches first. Add --history to include earlier revisions.
    #[arg(long)]
    latest: bool,
    /// Recorded at or after this UTC date, timestamp, or lookback such as 7d.
    #[arg(long, value_name = "TIME")]
    since: Option<String>,
    /// Recorded before this UTC date, timestamp, or lookback such as 1h.
    #[arg(long, value_name = "TIME")]
    before: Option<String>,
    /// Include claims whose conditions don't match the context.
    #[arg(long)]
    all_contexts: bool,
    /// Most cards to return.
    #[arg(long)]
    limit: Option<usize>,
    /// Token budget for the returned cards.
    #[arg(long)]
    budget: Option<usize>,
    /// Auto-expand up to the top N non-untrusted cards [default: 3].
    #[arg(long)]
    expand_top: Option<usize>,
}

#[derive(Args, Debug, Clone)]
struct BriefArgs {
    /// Optional prompt or query text to rank relevant memories against.
    query: Vec<String>,
    /// Scope to include (repeatable). When omitted in --hook-json mode, inferred from cwd.
    #[arg(long = "scope")]
    scopes: Vec<Scope>,
    #[command(flatten)]
    context: ContextArgs,
    /// Include only these claim kinds (repeatable).
    #[arg(long = "kind")]
    kinds: Vec<ClaimKind>,
    /// Include claims first recorded at or after a previous brief's as_of_offset.
    #[arg(long, value_name = "OFFSET", requires = "store_id")]
    since_offset: Option<u64>,
    /// Store identity from the same JSON briefing as --since-offset.
    #[arg(long, value_name = "ID", requires = "since_offset")]
    store_id: Option<String>,
    /// Maximum claims to include in the briefing [default: 3].
    #[arg(long)]
    limit: Option<usize>,
    /// Estimated token budget for the rendered briefing [default: 900].
    #[arg(long)]
    budget: Option<usize>,
    /// Read Copilot/Claude hook JSON from stdin (`prompt`, `cwd`) and emit `{"additionalContext": ...}` fail-open.
    #[arg(long)]
    hook_json: bool,
}

impl BriefArgs {
    fn local_brief(&self, store: &Store, req: BriefRequest) -> Result<hivemind_engine::Brief> {
        match (&self.store_id, self.since_offset) {
            (Some(id), Some(offset)) => Ok(store.brief_since(&req, id, offset)?),
            (None, None) => Ok(store.brief(&req)),
            _ => anyhow::bail!("--store-id and --since-offset must be supplied together"),
        }
    }

    fn params(
        &self,
        query: String,
        scopes: &[Scope],
        ctx: Context,
        workspace: Option<PathBuf>,
    ) -> serde_json::Value {
        serde_json::json!({
            "query": query, "scopes": scopes, "ctx": ctx.into_iter().collect::<Vec<_>>(),
            "workspace": workspace, "kinds": self.kinds,
            "since_offset": self.since_offset, "store_id": self.store_id,
            "limit": self.limit, "budget": self.budget,
        })
    }
}

#[derive(Args, Debug)]
struct ShowArgs {
    /// Claim ID or unique prefix.
    id: String,
    #[command(flatten)]
    context: ContextArgs,
    /// Include the content of evidence artifacts.
    #[arg(long)]
    evidence: bool,
}

#[derive(Args, Debug)]
struct RetractArgs {
    /// Claim ID or unique prefix.
    id: String,
    /// wrong, misrecorded, or duplicate.
    #[arg(long, default_value = "wrong")]
    reason: RetractReason,
    #[arg(long, default_value = "")]
    note: String,
    /// The claim that corrects this one.
    #[arg(long, value_name = "CLAIM")]
    corrected_by: Option<String>,
    #[arg(long)]
    idempotency_key: Option<String>,
}

#[derive(Args, Debug)]
struct ForgetArgs {
    /// Claim ID or unique prefix.
    id: String,
    /// Why this claim is being erased (privacy / compliance audit).
    #[arg(long)]
    reason: String,
    #[arg(long)]
    idempotency_key: Option<String>,
}

#[derive(Args, Debug)]
struct InvalidateArgs {
    /// Claim ID or unique prefix.
    id: String,
    /// Why the claim stopped being true, such as "fixed in commit 9e1f".
    #[arg(long)]
    reason: String,
    /// When it stopped being true [default: now].
    #[arg(long, value_name = "TIME")]
    at: Option<String>,
    #[arg(long)]
    idempotency_key: Option<String>,
}

#[derive(Args, Debug)]
struct LinkArgs {
    /// Source claim.
    from: String,
    /// Target claim.
    to: String,
    /// supports, contradicts, refines, related, or depends_on.
    #[arg(long)]
    kind: EdgeKind,
    #[arg(long)]
    note: Option<String>,
    #[command(flatten)]
    evidence: EvidenceArgs,
    #[arg(long)]
    idempotency_key: Option<String>,
}

#[derive(Args, Debug)]
struct FeedbackArgs {
    /// Claim ID or unique prefix.
    id: String,
    /// helpful, unhelpful, harmful, or not_applicable.
    outcome: Outcome,
    #[arg(long)]
    note: Option<String>,
    #[command(flatten)]
    evidence: EvidenceArgs,
    #[arg(long)]
    idempotency_key: Option<String>,
}

#[derive(Subcommand, Debug)]
enum LeaseCmd {
    /// Take an exclusive lease; prints the fencing token.
    Acquire(LeaseAcquireArgs),
    /// Extend a held lease (token required).
    Renew(LeaseRenewArgs),
    /// Release a held lease (token required).
    Release(LeaseReleaseArgs),
    /// Show one lease or list all.
    Show {
        /// Work item id [default: list all].
        work_item: Option<String>,
    },
}

#[derive(Args, Debug)]
struct LeaseAcquireArgs {
    /// Work item id, such as wi:parser or issue:42.
    work_item: String,
    /// Lease lifetime in seconds.
    #[arg(long, default_value_t = 3600)]
    ttl_secs: u64,
    #[arg(long)]
    note: Option<String>,
}

#[derive(Args, Debug)]
struct LeaseRenewArgs {
    work_item: String,
    /// Fencing token from acquire/renew.
    token: u64,
    #[arg(long, default_value_t = 3600)]
    ttl_secs: u64,
}

#[derive(Args, Debug)]
struct LeaseReleaseArgs {
    work_item: String,
    token: u64,
}

#[derive(Args, Debug)]
struct ImportArgs {
    /// File to import, or `-` for stdin.
    file: PathBuf,
    /// `jsonl` (Copilot) or `markdown`.
    #[arg(long, value_parser = ["jsonl", "markdown"], default_value = "jsonl")]
    format: String,
    /// Validate and count records without opening a store. Use --json for would_import.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Args, Debug)]
struct ExportArgs {
    /// Output file, or `-` for stdout.
    #[arg(long, short = 'o', default_value = "-")]
    output: PathBuf,
    /// `jsonl` (Copilot) or `markdown`.
    #[arg(long, value_parser = ["jsonl", "markdown"], default_value = "jsonl")]
    format: String,
    /// Max claims to export.
    #[arg(long, default_value_t = 10_000)]
    limit: usize,
}

#[derive(Args, Debug)]
struct PutArgs {
    /// File to store, or `-` for stdin.
    file: PathBuf,
    #[arg(long)]
    media_type: Option<String>,
    /// Name to record [default: the file name].
    #[arg(long)]
    name: Option<String>,
    /// Where the content came from.
    #[arg(long, default_value = "tool_output")]
    origin: Origin,
}

#[derive(Args, Debug)]
struct LogArgs {
    /// First offset to print.
    #[arg(long, default_value_t = 0)]
    from: u64,
    #[arg(long, default_value_t = 100)]
    limit: usize,
}

fn env_flag_true(name: &str) -> bool {
    match std::env::var(name) {
        Ok(v) => {
            let v = v.trim().to_ascii_lowercase();
            matches!(v.as_str(), "1" | "true" | "yes" | "on")
        }
        Err(_) => false,
    }
}

fn parse_pair(text: &str) -> Result<(String, String), String> {
    let (key, value) = text
        .split_once('=')
        .ok_or_else(|| format!("expected KEY=VALUE, got `{text}`"))?;
    let key = key.trim();
    if key.is_empty() {
        return Err(format!("empty key in `{text}`"));
    }
    Ok((key.to_owned(), value.trim().to_owned()))
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    if let Command::Watch(args) = &cli.command {
        return watch_cli::run(cli.dir.as_deref(), args, cli.json, &actor(&cli));
    }
    // A dry run checks only the input. Do not create a store or contend with
    // a running daemon just to validate a file.
    if let Command::Import(args) = &cli.command
        && args.dry_run
    {
        return run_import(None, args, &Output { json: cli.json });
    }
    let dir = match &cli.dir {
        Some(dir) => dir.clone(),
        None => default_dir()?,
    };

    match &cli.command {
        Command::Mcp { daemon } => {
            return hivemind::mcp::main_sync(dir, daemon.clone());
        }
        Command::Brief(args) if args.hook_json => {
            // Hooks must always fail open so they never block an interactive or headless agent turn.
            let _ = run_hook_brief(&dir, cli.no_fsync, &cli.embedder, args);
            return Ok(());
        }
        Command::Daemon(args) => {
            let mut args = args.clone();
            if args.dir.is_none() {
                args.dir = Some(dir);
            }
            if cli.no_fsync {
                args.no_fsync = true;
            }
            return hivemind::daemon::run(args);
        }
        Command::Serve(args) => {
            hivemind::obs::init_tracing();
            let root = match &args.root {
                Some(r) => r.clone(),
                None => default_root()?,
            };
            let listen: std::net::SocketAddr = args
                .listen
                .parse()
                .with_context(|| format!("invalid --listen {}", args.listen))?;
            let grpc_listen = if args.no_grpc {
                None
            } else if let Some(raw) = &args.grpc_listen {
                Some(
                    raw.parse()
                        .with_context(|| format!("invalid --grpc-listen {raw}"))?,
                )
            } else {
                Some(std::net::SocketAddr::new(listen.ip(), 8788))
            };
            let rt = tokio::runtime::Runtime::new()?;
            let require_tls = args.require_tls || env_flag_true("HIVEMIND_REQUIRE_TLS");
            let disable_dcr =
                !args.enable_dcr || args.disable_dcr || env_flag_true("HIVEMIND_DISABLE_DCR");
            let credentials = if args.managed_credentials {
                let credentials = server_credentials::load_or_create(&root)?;
                eprintln!(
                    "Using managed credentials from {}",
                    root.join(server_credentials::FILE_NAME).display()
                );
                credentials
            } else {
                server_credentials::Credentials {
                    bootstrap_token: args.token.clone().context("missing --token")?,
                    oauth_client_secret: args
                        .oauth_client_secret
                        .clone()
                        .context("missing --oauth-client-secret")?,
                    signing_key: args.signing_key.clone().context("missing --signing-key")?,
                }
            };
            return rt.block_on(hivemind::http::serve(hivemind::http::ServeArgs {
                tenant_access_path: args.tenant_access_path.clone(),
                root,
                listen,
                token: credentials.bootstrap_token,
                oauth_client_secret: credentials.oauth_client_secret,
                signing_key: credentials.signing_key,
                no_fsync: args.no_fsync || cli.no_fsync,
                default_tenant: args.default_tenant.clone(),
                public_base: args.public_base.clone(),
                oauth_client_id: args.oauth_client_id.clone(),
                access_token_ttl_secs: args.access_token_ttl_secs,
                refresh_token_ttl_secs: args.refresh_token_ttl_secs,
                require_tls,
                grpc_listen,
                token_rate_per_minute: args.token_rate_per_minute,
                register_rate_per_minute: args.register_rate_per_minute,
                rpc_rate_per_minute: args.rpc_rate_per_minute,
                oauth_clients_path: args.oauth_clients_path.clone(),
                oauth_refresh_path: args.oauth_refresh_path.clone(),
                disable_dcr,
                embedder: args.embedder.clone(),
            }));
        }
        Command::Backup(args) => {
            if args.tenant.is_none()
                && let Ok(mut client) = hivemind::client::Client::connect(&dir)
            {
                let report = client.call("backup", serde_json::json!({ "dest": args.dest }))?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    println!(
                        "backed up {} segments (next_offset {}) to {}",
                        report["segments"],
                        report["next_offset"],
                        report["dest"].as_str().unwrap_or("?")
                    );
                }
                return Ok(());
            }
            let store_dir = if let Some(tenant) = &args.tenant {
                let root = match &args.root {
                    Some(r) => r.clone(),
                    None => default_root()?,
                };
                hivemind::tenant::ensure_tenant_dir(&root, tenant)?
            } else {
                dir.clone()
            };
            let durability = if cli.no_fsync {
                hivemind_engine::Durability::NoFsync
            } else {
                hivemind_engine::Durability::Fsync
            };
            let store = Store::open(
                &store_dir,
                hivemind_engine::Options {
                    durability,
                    ..hivemind_engine::Options::default()
                },
            )?;
            let report = store.backup_segments(&args.dest)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "backed up {} segments (next_offset {}) to {}",
                    report.segments,
                    report.next_offset,
                    report.dest.display()
                );
            }
            return Ok(());
        }
        _ => {}
    }

    let mut backend =
        hivemind::backend::Backend::open_with_embedder(&dir, cli.no_fsync, &cli.embedder)
            .with_context(|| format!("opening store at {}", dir.display()))?;
    if let Some(store) = backend.store() {
        let recovery = store.recovery();
        if recovery.truncated_bytes > 0 {
            eprintln!(
                "warning: removed {} bytes of a torn, unacknowledged write from the end of the log; recorded as a `recovered` event",
                recovery.truncated_bytes
            );
        }
    }
    let actor = actor(&cli);
    let out = Output { json: cli.json };

    // Prefer the daemon for the core memory commands when it is running.
    if backend.is_daemon() {
        return run_via_daemon(&mut backend, &cli, actor, out);
    }

    let store = backend.store().expect("local backend always has a store");

    match cli.command {
        Command::Init => {
            let manifest = store.manifest();
            if out.json {
                out.print_json(manifest)
            } else {
                println!(
                    "store {} at {} (created {})",
                    manifest.store_id,
                    store.dir().display(),
                    manifest.created_at
                );
                Ok(())
            }
        }
        Command::Remember(args) => remember(store, &actor, args, &out),
        Command::Recall(args) => {
            let query = Query {
                text: args.query.join(" "),
                scopes: args.scopes,
                kinds: args.kinds,
                about: args.about,
                context: context(&args.context),
                include_history: args.history,
                timeline: args.timeline,
                latest: args.latest,
                recorded: RecordedWindow::parse(
                    args.since.as_deref(),
                    args.before.as_deref(),
                    Timestamp::now(),
                )?,
                include_inapplicable: args.all_contexts,
                limit: args.limit,
                budget_tokens: args.budget,
                entity_boost: true,
                expand_top: args.expand_top.unwrap_or(DEFAULT_EXPAND_TOP),
                ..Query::default()
            };
            let result = store.recall(&query);
            if out.json {
                out.print_json(&result)
            } else {
                print_recall(result.into());
                Ok(())
            }
        }
        Command::Brief(args) => {
            let ws = workspace_root(&args.context).or_else(|| std::env::current_dir().ok());
            let req = BriefRequest {
                text: args.query.join(" "),
                scopes: args.scopes.clone(),
                kinds: args.kinds.clone(),
                context: context(&args.context),
                workspace: ws,
                limit: args.limit,
                budget_tokens: args.budget,
                ..BriefRequest::default()
            };
            let brief = args.local_brief(store, req)?;
            if out.json {
                out.print_json(&brief)
            } else {
                if !brief.rendered.is_empty() {
                    print!("{}", brief.rendered);
                }
                Ok(())
            }
        }
        Command::Show(args) => {
            let id = store.resolve(&args.id)?;
            let ctx = context(&args.context);
            let workspace = workspace_root(&args.context);
            let detail = store
                .get_with_workspace(&id, (!ctx.is_empty()).then_some(&ctx), workspace.as_deref())
                .ok_or_else(|| anyhow!("claim {id} not found"))?;
            if out.json {
                out.print_json(&detail)
            } else {
                print_detail(store, &detail, args.evidence)
            }
        }
        Command::Retract(args) => {
            let id = store.resolve(&args.id)?;
            let corrected_by = args.corrected_by.map(|c| store.resolve(&c)).transpose()?;
            let receipt = store.retract(
                &actor,
                id,
                args.reason,
                &args.note,
                corrected_by,
                args.idempotency_key,
            )?;
            out.receipt(&receipt, "retracted")
        }
        Command::Forget(args) => {
            let id = store.resolve(&args.id)?;
            let receipt = store.forget(&actor, id, &args.reason, args.idempotency_key)?;
            out.receipt(&receipt, "forgotten")
        }
        Command::Invalidate(args) => {
            let id = store.resolve(&args.id)?;
            let at = args.at.as_deref().map(parse_time).transpose()?;
            let receipt = store.invalidate(&actor, id, at, &args.reason, args.idempotency_key)?;
            out.receipt(&receipt, "invalidated")
        }
        Command::Link(args) => {
            let from = store.resolve(&args.from)?;
            let to = store.resolve(&args.to)?;
            let evidence = collect_evidence(store, &actor, &args.evidence)?;
            let receipt = store.link(
                &actor,
                from,
                to,
                args.kind,
                args.note.as_deref(),
                evidence,
                args.idempotency_key,
            )?;
            out.receipt(&receipt, "linked")
        }
        Command::Feedback(args) => {
            let id = store.resolve(&args.id)?;
            let evidence = collect_evidence(store, &actor, &args.evidence)?;
            let receipt = store.feedback(
                &actor,
                id,
                args.outcome,
                args.note.as_deref(),
                evidence,
                args.idempotency_key,
            )?;
            out.receipt(&receipt, "recorded feedback")
        }
        Command::Lease(cmd) => run_lease(store, &actor, cmd, &out),
        Command::Import(args) => run_import(Some((store, &actor)), &args, &out),
        Command::Export(args) => run_export(store, args, &out),
        Command::Put(args) => {
            let (bytes, default_name) = if args.file == Path::new("-") {
                let mut bytes = Vec::new();
                io::stdin().read_to_end(&mut bytes)?;
                (bytes, None)
            } else {
                let bytes = fs::read(&args.file)
                    .with_context(|| format!("reading {}", args.file.display()))?;
                let name = args
                    .file
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned());
                (bytes, name)
            };
            let (hash, receipt) = store.put_artifact(
                &actor,
                &bytes,
                args.media_type,
                args.name.or(default_name),
                args.origin,
            )?;
            if out.json {
                out.print_json(&serde_json::json!({ "hash": hash, "receipt": receipt }))
            } else {
                println!("{hash}");
                Ok(())
            }
        }
        Command::Cat { hash } => {
            io::stdout().write_all(&store.artifact(&hash)?)?;
            Ok(())
        }
        Command::Log(args) => {
            let mut stdout = io::stdout().lock();
            for (offset, event) in store.events(args.from, args.limit)? {
                let line = serde_json::json!({ "offset": offset, "event": event });
                serde_json::to_writer(&mut stdout, &line)?;
                writeln!(stdout)?;
            }
            Ok(())
        }
        Command::Stats => {
            let stats = store.stats();
            if out.json {
                return out.print_json(&stats);
            }
            println!("store      {}", stats.store_id);
            println!("events     {}", stats.events);
            println!("claims     {} {:?}", stats.claims, stats.by_status);
            println!("kinds      {:?}", stats.by_kind);
            println!("edges      {}", stats.edges);
            println!("artifacts  {}", stats.artifacts);
            println!("entities   {}", stats.entities);
            println!("terms      {}", stats.terms);
            println!("interned   {}", stats.interned_strings);
            println!(
                "log        {} segments, {} bytes",
                stats.log_segments, stats.log_bytes
            );
            for (offset, bytes) in &stats.recoveries {
                println!(
                    "recovery   removed a torn write of {bytes} bytes (event at offset {offset})"
                );
            }
            Ok(())
        }
        Command::Verify => {
            let report = store.verify()?;
            if out.json {
                out.print_json(&report)?;
            } else {
                println!(
                    "checked {} events in {} segments and {} blobs",
                    report.events, report.log_segments, report.blobs
                );
                for problem in &report.problems {
                    println!("problem: {problem}");
                }
            }
            if report.is_ok() {
                Ok(())
            } else {
                Err(anyhow!(
                    "verification found {} problems",
                    report.problems.len()
                ))
            }
        }
        Command::DebugWriteLoop { count } => debug_write_loop(store, &actor, count),
        Command::Mcp { .. }
        | Command::Daemon(_)
        | Command::Serve(_)
        | Command::Backup(_)
        | Command::Watch(_) => {
            unreachable!("handled before opening store")
        }
    }
}

fn run_via_daemon(
    backend: &mut hivemind::backend::Backend,
    cli: &Cli,
    actor: Actor,
    out: Output,
) -> Result<()> {
    use serde_json::json;
    let actor_params = actor_params(&actor);
    match &cli.command {
        Command::Init => {
            let hello = backend
                .call_daemon("hello", json!({}))?
                .expect("daemon backend");
            if out.json {
                out.print_json(&hello)
            } else {
                println!(
                    "daemon store {} (next offset {})",
                    hello["store_id"], hello["next_offset"]
                );
                Ok(())
            }
        }
        Command::Remember(args) => {
            let mut evidence_artifacts = args.evidence_artifacts.clone();
            for path in &args.evidence.files {
                let bytes =
                    fs::read(path).with_context(|| format!("reading {}", path.display()))?;
                let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
                let put_res = backend
                    .call_daemon(
                        "put",
                        json!({
                            "data_base64": base64::Engine::encode(
                                &base64::engine::general_purpose::STANDARD,
                                &bytes,
                            ),
                            "name": name,
                            "origin": Origin::ToolOutput,
                            "actor": actor_params,
                        }),
                    )?
                    .expect("daemon backend");
                let hash: BlobHash = serde_json::from_value(put_res["hash"].clone())?;
                evidence_artifacts.push(hash);
            }
            let mut citations = args.cites.clone();
            if let Some(root) = args
                .workspace
                .as_ref()
                .cloned()
                .or_else(|| std::env::var_os("HIVEMIND_WORKSPACE").map(PathBuf::from))
            {
                for citation in &mut citations {
                    if citation.content_hash.is_none() {
                        citation.content_hash = Some(
                            hivemind_core::hash_file_citation(&root, citation)
                                .map_err(|e| anyhow!("hashing citation {citation}: {e}"))?,
                        );
                    }
                }
            }
            let params = json!({
                "statement": args.statement,
                "kind": args.kind,
                "scope": args.scope,
                "about": args.about,
                "if_absent_about": args.if_absent_about,
                "lease": args.lease,
                "lease_token": args.lease_token,
                "when": args.when,
                "fields": args.fields,
                "origin": args.origin,
                "method": args.method,
                "evidence_artifacts": evidence_artifacts,
                "evidence_urls": args.evidence.urls,
                "quotes": args.evidence.quotes,
                "cites": citations,
                "derived_from": args.derived_from,
                "valid_from": args.valid_from,
                "review_by": args.review_by,
                "supersedes": args.supersedes,
                "idempotency_key": args.idempotency_key,
                "actor": actor_params,
            });
            let result = backend
                .call_daemon("remember", params)?
                .expect("daemon backend");
            if out.json {
                out.print_json(&result)
            } else {
                println!(
                    "{} {} at offset {}",
                    if result["replayed"] == true {
                        "already recorded"
                    } else {
                        "remembered"
                    },
                    result["claim"].as_str().unwrap_or("?"),
                    result["offset"]
                );
                Ok(())
            }
        }
        Command::Recall(args) => {
            let ctx: Vec<(String, String)> = context(&args.context).into_iter().collect();
            let params = json!({
                "query": args.query.join(" "),
                "scopes": args.scopes,
                "kinds": args.kinds,
                "about": args.about,
                "ctx": ctx,
                "history": args.history,
                "timeline": args.timeline,
                "latest": args.latest,
                "since": args.since,
                "before": args.before,
                "all_contexts": args.all_contexts,
                "limit": args.limit,
                "budget": args.budget,
                "expand_top": args.expand_top,
                "actor": actor_params,
            });
            let result = backend
                .call_daemon("recall", params)?
                .expect("daemon backend");
            if out.json {
                out.print_json(&result)
            } else {
                print_recall(
                    serde_json::from_value(result)
                        .context("cannot render recall response from hivemindd (try --json)")?,
                );
                Ok(())
            }
        }
        Command::Brief(args) => {
            let ws = workspace_root(&args.context).or_else(|| std::env::current_dir().ok());
            let params = args.params(
                args.query.join(" "),
                &args.scopes,
                context(&args.context),
                ws,
            );
            let result = backend
                .call_daemon("brief", params)?
                .expect("daemon backend");
            if out.json {
                out.print_json(&result)
            } else {
                if let Some(rendered) = result.get("rendered").and_then(|v| v.as_str())
                    && !rendered.is_empty()
                {
                    print!("{rendered}");
                }
                Ok(())
            }
        }
        Command::Show(args) => {
            let ctx: Vec<(String, String)> = context(&args.context).into_iter().collect();
            let params = json!({
                "id": args.id,
                "ctx": ctx,
                "workspace": workspace_root(&args.context),
                "actor": actor_params,
            });
            let result = backend
                .call_daemon("show", params)?
                .expect("daemon backend");
            if out.json {
                out.print_json(&result)
            } else {
                println!("{}", serde_json::to_string_pretty(&result)?);
                Ok(())
            }
        }
        Command::Retract(args) => {
            let params = json!({
                "id": args.id,
                "reason": args.reason,
                "note": args.note,
                "corrected_by": args.corrected_by,
                "idempotency_key": args.idempotency_key,
                "actor": actor_params,
            });
            let result = backend
                .call_daemon("retract", params)?
                .expect("daemon backend");
            daemon_receipt(&out, &result, "retracted")
        }
        Command::Forget(args) => {
            let params = json!({
                "id": args.id,
                "reason": args.reason,
                "idempotency_key": args.idempotency_key,
                "actor": actor_params,
            });
            let result = backend
                .call_daemon("forget", params)?
                .expect("daemon backend");
            daemon_receipt(&out, &result, "forgotten")
        }
        Command::Invalidate(args) => {
            let params = json!({
                "id": args.id,
                "reason": args.reason,
                "at": args.at,
                "idempotency_key": args.idempotency_key,
                "actor": actor_params,
            });
            let result = backend
                .call_daemon("invalidate", params)?
                .expect("daemon backend");
            daemon_receipt(&out, &result, "invalidated")
        }
        Command::Link(args) => {
            let params = json!({
                "from": args.from,
                "to": args.to,
                "kind": args.kind,
                "note": args.note,
                "idempotency_key": args.idempotency_key,
                "actor": actor_params,
            });
            let result = backend
                .call_daemon("link", params)?
                .expect("daemon backend");
            daemon_receipt(&out, &result, "linked")
        }
        Command::Feedback(args) => {
            let params = json!({
                "id": args.id,
                "outcome": args.outcome,
                "note": args.note,
                "idempotency_key": args.idempotency_key,
                "actor": actor_params,
            });
            let result = backend
                .call_daemon("feedback", params)?
                .expect("daemon backend");
            daemon_receipt(&out, &result, "recorded feedback")
        }
        Command::Log(args) => {
            let params = json!({ "from": args.from, "limit": args.limit });
            let result = backend
                .call_daemon("changes_since", params)?
                .expect("daemon backend");
            let mut stdout = io::stdout().lock();
            if let Some(events) = result["events"].as_array() {
                for event in events {
                    serde_json::to_writer(&mut stdout, event)?;
                    writeln!(stdout)?;
                }
            }
            Ok(())
        }
        Command::Stats => {
            let result = backend
                .call_daemon("stats", json!({}))?
                .expect("daemon backend");
            if out.json {
                out.print_json(&result)
            } else {
                println!("{}", serde_json::to_string_pretty(&result)?);
                Ok(())
            }
        }
        Command::Lease(cmd) => match cmd {
            LeaseCmd::Acquire(args) => {
                let params = json!({
                    "work_item": args.work_item,
                    "ttl_secs": args.ttl_secs,
                    "note": args.note,
                    "actor": actor_params,
                });
                let result = backend
                    .call_daemon("lease_acquire", params)?
                    .expect("daemon backend");
                print_lease_json(&out, &result)
            }
            LeaseCmd::Renew(args) => {
                let params = json!({
                    "work_item": args.work_item,
                    "token": args.token,
                    "ttl_secs": args.ttl_secs,
                    "actor": actor_params,
                });
                let result = backend
                    .call_daemon("lease_renew", params)?
                    .expect("daemon backend");
                print_lease_json(&out, &result)
            }
            LeaseCmd::Release(args) => {
                let params = json!({
                    "work_item": args.work_item,
                    "token": args.token,
                    "actor": actor_params,
                });
                let result = backend
                    .call_daemon("lease_release", params)?
                    .expect("daemon backend");
                print_lease_json(&out, &result)
            }
            LeaseCmd::Show { work_item } => {
                let params = json!({ "work_item": work_item });
                let result = backend
                    .call_daemon("lease_show", params)?
                    .expect("daemon backend");
                out.print_json(&result)
            }
        },
        Command::Put(args) => {
            let (bytes, default_name) = if args.file == Path::new("-") {
                let mut bytes = Vec::new();
                io::stdin().read_to_end(&mut bytes)?;
                (bytes, None)
            } else {
                let bytes = fs::read(&args.file)
                    .with_context(|| format!("reading {}", args.file.display()))?;
                let name = args
                    .file
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned());
                (bytes, name)
            };
            let result = backend
                .call_daemon(
                    "put",
                    json!({
                        "data_base64": base64::Engine::encode(
                            &base64::engine::general_purpose::STANDARD,
                            &bytes,
                        ),
                        "media_type": args.media_type,
                        "name": args.name.clone().or(default_name),
                        "origin": args.origin,
                        "actor": actor_params,
                    }),
                )?
                .expect("daemon backend");
            if out.json {
                out.print_json(&result)
            } else {
                println!("{}", result["hash"].as_str().unwrap_or("?"));
                Ok(())
            }
        }
        Command::Import(_)
        | Command::Export(_)
        | Command::Cat { .. }
        | Command::Verify
        | Command::DebugWriteLoop { .. }
        | Command::Serve(_)
        | Command::Backup(_) => Err(anyhow!(
            "this command needs direct store access; stop hivemindd or use a different --dir"
        )),
        Command::Mcp { .. } | Command::Daemon(_) | Command::Watch(_) => {
            unreachable!("handled earlier")
        }
    }
}

fn run_import(
    destination: Option<(&Store, &Actor)>,
    args: &ImportArgs,
    out: &Output,
) -> Result<()> {
    let reader: Box<dyn io::BufRead> = if args.file == Path::new("-") {
        Box::new(io::stdin().lock())
    } else {
        let file = fs::File::open(&args.file)
            .with_context(|| format!("opening {}", args.file.display()))?;
        Box::new(io::BufReader::new(file))
    };
    let report = hivemind::exchange::import_reader(reader, &args.format, destination)
        .with_context(|| format!("importing {}", args.file.display()))?;
    if args.dry_run {
        let n = report.validated;
        if out.json {
            return out.print_json(&serde_json::json!({"dry_run":true,"would_import":n}));
        }
        let format = if args.format == "jsonl" {
            "Copilot JSONL"
        } else {
            "Markdown"
        };
        let noun = if n == 1 { "memory" } else { "memories" };
        println!("dry-run: {n} {format} {noun} would be imported");
        return Ok(());
    }
    let ids = report.claims;
    if out.json {
        out.print_json(&serde_json::json!({ "imported": ids.len(), "claims": ids }))
    } else {
        println!("imported {} claims", ids.len());
        Ok(())
    }
}

fn run_export(store: &Store, args: ExportArgs, out: &Output) -> Result<()> {
    let body = match args.format.as_str() {
        "jsonl" => {
            let memories = hivemind::exchange::export_copilot_jsonl(store, args.limit)?;
            let mut buf = Vec::new();
            hivemind::exchange::write_copilot_jsonl(&mut buf, &memories)?;
            buf
        }
        "markdown" => hivemind::exchange::export_markdown(store, args.limit)?.into_bytes(),
        other => anyhow::bail!("unsupported export format `{other}`"),
    };
    if args.output == Path::new("-") {
        io::stdout().write_all(&body)?;
        if out.json {
            // already wrote the payload; ignore --json for stream formats
        }
        Ok(())
    } else {
        fs::write(&args.output, &body)
            .with_context(|| format!("writing {}", args.output.display()))?;
        if out.json {
            out.print_json(&serde_json::json!({
                "path": args.output,
                "bytes": body.len(),
                "format": args.format,
            }))
        } else {
            println!("wrote {} bytes to {}", body.len(), args.output.display());
            Ok(())
        }
    }
}

fn print_lease_json(out: &Output, result: &serde_json::Value) -> Result<()> {
    if out.json {
        return out.print_json(result);
    }
    let lease = &result["lease"];
    println!(
        "lease {} token {} holder {} expires {} active={}",
        lease["work_item"].as_str().unwrap_or("?"),
        lease["token"],
        lease["holder"].as_str().unwrap_or("?"),
        lease["expires_at"].as_str().unwrap_or("?"),
        lease["active"]
    );
    Ok(())
}

fn run_lease(store: &Store, actor: &Actor, cmd: LeaseCmd, out: &Output) -> Result<()> {
    match cmd {
        LeaseCmd::Acquire(args) => {
            let receipt = store.acquire_lease(
                actor,
                &args.work_item,
                std::time::Duration::from_secs(args.ttl_secs),
                args.note.as_deref(),
            )?;
            if out.json {
                out.print_json(&receipt)
            } else {
                println!(
                    "acquired {} token {} expires {}",
                    receipt.lease.work_item, receipt.lease.token, receipt.lease.expires_at
                );
                Ok(())
            }
        }
        LeaseCmd::Renew(args) => {
            let receipt = store.renew_lease(
                actor,
                &args.work_item,
                args.token,
                std::time::Duration::from_secs(args.ttl_secs),
            )?;
            if out.json {
                out.print_json(&receipt)
            } else {
                println!(
                    "renewed {} token {} expires {}",
                    receipt.lease.work_item, receipt.lease.token, receipt.lease.expires_at
                );
                Ok(())
            }
        }
        LeaseCmd::Release(args) => {
            let receipt = store.release_lease(actor, &args.work_item, args.token)?;
            if out.json {
                out.print_json(&receipt)
            } else {
                println!(
                    "released {} token {}",
                    receipt.lease.work_item, receipt.lease.token
                );
                Ok(())
            }
        }
        LeaseCmd::Show { work_item } => {
            if let Some(id) = work_item {
                let lease = store
                    .lease(&id)
                    .ok_or_else(|| anyhow!("no lease for `{id}`"))?;
                if out.json {
                    out.print_json(&lease)
                } else {
                    println!(
                        "{} token {} holder {} expires {} active={}",
                        lease.work_item, lease.token, lease.holder, lease.expires_at, lease.active
                    );
                    Ok(())
                }
            } else {
                let leases = store.leases();
                if out.json {
                    out.print_json(&leases)
                } else if leases.is_empty() {
                    println!("(no leases)");
                    Ok(())
                } else {
                    for lease in leases {
                        println!(
                            "{} token {} holder {} expires {} active={}",
                            lease.work_item,
                            lease.token,
                            lease.holder,
                            lease.expires_at,
                            lease.active
                        );
                    }
                    Ok(())
                }
            }
        }
    }
}

fn daemon_receipt(out: &Output, result: &serde_json::Value, verb: &str) -> Result<()> {
    if out.json {
        out.print_json(result)
    } else {
        println!(
            "{verb} at offset {}",
            result["offset"].as_u64().unwrap_or(0)
        );
        Ok(())
    }
}

fn default_dir() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").ok_or_else(|| anyhow!("set HOME or pass --dir"))?;
    Ok(PathBuf::from(home).join(".hivemind").join("store"))
}

fn default_root() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").ok_or_else(|| anyhow!("set HOME or pass --root"))?;
    Ok(PathBuf::from(home).join(".hivemind"))
}

fn actor(cli: &Cli) -> Actor {
    let principal = cli
        .principal
        .clone()
        .or_else(|| std::env::var("USER").ok())
        .unwrap_or_else(|| "local".to_owned());
    Actor {
        principal,
        kind: if cli.human {
            ActorKind::Human
        } else {
            ActorKind::Agent
        },
        agent: cli.agent.clone(),
        session: cli.session.clone(),
    }
}

fn actor_params(actor: &Actor) -> serde_json::Value {
    serde_json::json!({
        "principal": actor.principal,
        "agent": actor.agent,
        "session": actor.session,
        "human": matches!(actor.kind, ActorKind::Human),
    })
}

fn workspace_root(args: &ContextArgs) -> Option<PathBuf> {
    if let Some(dir) = &args.workspace {
        return Some(dir.clone());
    }
    if args.here {
        return std::env::current_dir().ok();
    }
    None
}

fn context(args: &ContextArgs) -> Context {
    let mut ctx: Context = args.ctx.iter().cloned().collect();
    if args.here {
        ctx.entry("os".into())
            .or_insert_with(|| std::env::consts::OS.to_owned());
        ctx.entry("arch".into())
            .or_insert_with(|| std::env::consts::ARCH.to_owned());
    }
    if let Some(root) = workspace_root(args) {
        hivemind_core::merge_lockfile_fingerprint(&root, &mut ctx);
    }
    ctx
}

fn infer_hook_scope(path: &Path) -> Option<Scope> {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        let home_resolved = fs::canonicalize(&home).unwrap_or(home);
        if resolved == home_resolved {
            return Some(Scope::Global);
        }
    }
    let name = std::process::Command::new("git")
        .arg("-C")
        .arg(path)
        .args(["rev-parse", "--show-toplevel"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|top| {
            Path::new(top.trim())
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        })
        .or_else(|| {
            resolved
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        })?;
    let slug: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        None
    } else {
        format!("project:{trimmed}").parse().ok()
    }
}

fn run_hook_brief(
    dir: &Path,
    no_fsync: bool,
    embedder: &hivemind::embedder::EmbedderArgs,
    args: &BriefArgs,
) -> Result<()> {
    use std::io::IsTerminal as _;

    if !dir.join("MANIFEST").is_file() {
        return Ok(());
    }

    let payload: serde_json::Value = if io::stdin().is_terminal() {
        serde_json::Value::Null
    } else {
        let mut raw = String::new();
        let _ = io::stdin().read_to_string(&mut raw);
        serde_json::from_str(raw.trim()).unwrap_or(serde_json::Value::Null)
    };

    let query_text = if !args.query.is_empty() {
        args.query.join(" ")
    } else {
        payload
            .get("prompt")
            .or_else(|| payload.get("userPrompt"))
            .or_else(|| payload.get("user_prompt"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned()
    };

    let hook_cwd = args
        .context
        .workspace
        .clone()
        .or_else(|| {
            payload
                .get("cwd")?
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| std::env::current_dir().ok());

    let mut scopes = args.scopes.clone();
    if scopes.is_empty()
        && let Some(inferred) = hook_cwd.as_deref().and_then(infer_hook_scope)
    {
        scopes.push(inferred);
    }
    if !scopes.contains(&Scope::Global) {
        scopes.push(Scope::Global);
    }

    let mut context_args = args.context.clone();
    if context_args.here {
        context_args.workspace = hook_cwd.clone();
    }
    let ctx_map = context(&context_args);
    let backend = hivemind::backend::Backend::open_with_embedder(dir, no_fsync, embedder)?;
    let rendered = match backend {
        hivemind::backend::Backend::Daemon(mut client) => {
            let result =
                client.call("brief", args.params(query_text, &scopes, ctx_map, hook_cwd))?;
            result["rendered"].as_str().unwrap_or_default().to_owned()
        }
        hivemind::backend::Backend::Local(store) => {
            args.local_brief(
                &store,
                BriefRequest {
                    text: query_text,
                    scopes,
                    kinds: args.kinds.clone(),
                    context: ctx_map,
                    workspace: hook_cwd,
                    limit: args.limit,
                    budget_tokens: args.budget,
                    ..BriefRequest::default()
                },
            )?
            .rendered
        }
    };

    // Verify the response as well: a running daemon may predate the CLI.
    let budget = args
        .budget
        .unwrap_or(hivemind_engine::DEFAULT_BRIEF_BUDGET_TOKENS);
    if !rendered.is_empty() && hivemind_engine::recall::estimate_tokens(&rendered) <= budget {
        println!("{}", serde_json::json!({ "additionalContext": rendered }));
    }
    Ok(())
}

fn parse_time(text: &str) -> Result<Timestamp> {
    Ok(Timestamp::parse_relative(text, Timestamp::now())?)
}

/// Stores evidence files as artifacts and combines them with URLs and quotes.
fn collect_evidence(store: &Store, actor: &Actor, args: &EvidenceArgs) -> Result<Vec<EvidenceRef>> {
    let mut evidence = Vec::new();
    for path in &args.files {
        let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
        let (hash, _) = store.put_artifact(actor, &bytes, None, name, Origin::ToolOutput)?;
        evidence.push(EvidenceRef::Artifact(hash));
    }
    evidence.extend(args.urls.iter().cloned().map(EvidenceRef::Url));
    evidence.extend(args.quotes.iter().cloned().map(EvidenceRef::Quote));
    Ok(evidence)
}

fn remember(store: &Store, actor: &Actor, args: RememberArgs, out: &Output) -> Result<()> {
    let now = Timestamp::now();
    let mut data = ClaimData::new(args.kind, args.statement, args.scope);
    data.about = args.about;
    data.applies_when = args.when.into_iter().collect();
    for (key, value) in args.fields {
        data.payload.insert(key, serde_json::Value::String(value));
    }
    data.valid_from = args
        .valid_from
        .as_deref()
        .map(|t| Timestamp::parse_relative(t, now))
        .transpose()?;
    data.review_by = args
        .review_by
        .as_deref()
        .map(|t| Timestamp::parse_relative(t, now))
        .transpose()?;
    let mut citations = args.cites;
    if let Some(root) = args
        .workspace
        .as_ref()
        .cloned()
        .or_else(|| std::env::var_os("HIVEMIND_WORKSPACE").map(PathBuf::from))
    {
        for citation in &mut citations {
            if citation.content_hash.is_none() {
                citation.content_hash = Some(
                    hivemind_core::hash_file_citation(&root, citation)
                        .map_err(|e| anyhow!("hashing citation {citation}: {e}"))?,
                );
            }
        }
    }
    let mut evidence: Vec<_> = args
        .evidence_artifacts
        .into_iter()
        .map(EvidenceRef::Artifact)
        .collect();
    evidence.extend(collect_evidence(store, actor, &args.evidence)?);
    data.provenance = Provenance {
        method: args.method.unwrap_or(if actor.kind == ActorKind::Human {
            Method::Human
        } else {
            Method::AgentAuthored
        }),
        origin: args.origin,
        evidence,
        citations,
        derived_from: resolve_all(store, &args.derived_from)?,
    };
    let request = Remember {
        data,
        supersedes: resolve_all(store, &args.supersedes)?,
        idempotency_key: args.idempotency_key,
    };
    let guard = args.if_absent_about.as_deref();
    let receipt = match (args.lease, args.lease_token) {
        (Some(item), Some(token)) => {
            store.remember_with_lease(actor, request, guard, &item, token)?
        }
        (None, None) => store.remember_with_guard(actor, request, guard)?,
        _ => anyhow::bail!("--lease and --lease-token must be supplied together"),
    };
    if out.json {
        return out.print_json(&receipt);
    }
    let claim = receipt.claim.map(|c| c.to_string()).unwrap_or_default();
    if receipt.replayed {
        println!("already recorded {claim} (offset {})", receipt.offset);
    } else {
        println!("remembered {claim} (offset {})", receipt.offset);
    }
    if !receipt.similar.is_empty() {
        println!("\nsimilar claims in this scope; corroborate, supersede, or link them:");
        for card in &receipt.similar {
            println!("\n{}", render_card(card));
        }
    }
    Ok(())
}

fn resolve_all(store: &Store, ids: &[String]) -> Result<Vec<ClaimId>> {
    ids.iter()
        .map(|id| store.resolve(id).map_err(Into::into))
        .collect()
}

/// Text output needs only the cards and summary. The engine's static ranking
/// name stays in the full JSON response and need not be decoded from the wire.
#[derive(serde::Deserialize)]
struct RecallDisplay {
    cards: Vec<hivemind_engine::Card>,
    matched: usize,
    omitted: usize,
    estimated_tokens: usize,
    as_of_offset: u64,
}

impl From<Recall> for RecallDisplay {
    fn from(result: Recall) -> Self {
        Self {
            cards: result.cards,
            matched: result.matched,
            omitted: result.omitted,
            estimated_tokens: result.estimated_tokens,
            as_of_offset: result.as_of_offset,
        }
    }
}

fn print_recall(result: RecallDisplay) {
    if result.cards.is_empty() {
        println!("no matching memories");
        return;
    }
    for card in &result.cards {
        println!("{}\n", render_card(card));
    }
    println!(
        "{} of {} shown ({} omitted), about {} tokens, as of offset {}",
        result.cards.len(),
        result.matched,
        result.omitted,
        result.estimated_tokens,
        result.as_of_offset
    );
}

fn print_detail(store: &Store, detail: &ClaimDetail, with_evidence: bool) -> Result<()> {
    println!("{} ({}, {})", detail.id, detail.kind, detail.status);
    println!("{}\n", detail.statement);
    println!("scope        {}", detail.scope);
    println!(
        "belief       {} / trust {} ({} independent, {})",
        detail.belief.verification,
        detail.belief.trust,
        detail.belief.independent_support,
        detail.belief.policy
    );
    let agent = detail
        .author
        .agent
        .as_deref()
        .map(|a| format!(", {a}"))
        .unwrap_or_default();
    println!(
        "recorded     {} by {} ({}{agent}) at offset {}",
        detail.recorded_at, detail.author.principal, detail.author.kind, detail.offset
    );
    let taint = if detail.tainted {
        " (tainted: external content)"
    } else {
        ""
    };
    println!(
        "provenance   {} from {}{taint}",
        detail.provenance.method, detail.provenance.origin
    );
    if !detail.about.is_empty() {
        println!("about        {}", detail.about.join(", "));
    }
    if !detail.applies_when.is_empty() {
        let conditions: Vec<String> = detail
            .applies_when
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        println!("applies when {}", conditions.join(", "));
    }
    if let Some(applicability) = &detail.applicability {
        println!("applicable   {}", serde_json::to_string(applicability)?);
    }
    for (key, value) in &detail.payload {
        match value {
            serde_json::Value::String(s) => println!("{key:<12} {s}"),
            other => println!("{key:<12} {other}"),
        }
    }
    if let Some(at) = detail.valid_from {
        println!("valid from   {at}");
    }
    if let Some(at) = detail.review_by {
        println!("review by    {at}");
    }
    for citation in &detail.provenance.citations {
        println!("cites        {citation}");
    }
    for check in &detail.citation_checks {
        let detail = check.detail.as_deref().unwrap_or("");
        if detail.is_empty() {
            println!("cite check   {} {}", check.citation, check.status.as_str());
        } else {
            println!(
                "cite check   {} {} ({detail})",
                check.citation,
                check.status.as_str()
            );
        }
    }
    for evidence in &detail.provenance.evidence {
        match evidence {
            EvidenceRef::Artifact(hash) => {
                let info = store.artifact_info(hash);
                let name = info
                    .as_ref()
                    .and_then(|i| i.name.clone())
                    .unwrap_or_default();
                let size = info.map(|i| i.size).unwrap_or_default();
                println!("evidence     {hash} {name} ({size} bytes)");
                if with_evidence {
                    let bytes = store.artifact(hash)?;
                    for line in String::from_utf8_lossy(&bytes).lines().take(40) {
                        println!("  | {line}");
                    }
                }
            }
            EvidenceRef::Url(url) => println!("evidence     {url}"),
            EvidenceRef::Quote(quote) => println!("evidence     \"{quote}\""),
            EvidenceRef::Claim(claim) => println!("evidence     {claim}"),
        }
    }
    for id in &detail.supersedes {
        println!("supersedes   {id}");
    }
    if let Some(next) = detail.superseded_by {
        println!("superseded   by {next}");
    }
    if let Some(r) = &detail.retraction {
        println!(
            "retracted    {} by {} at {}: {}",
            r.reason, r.by, r.recorded_at, r.note
        );
    }
    if let Some(i) = &detail.invalidation {
        println!("invalidated  at {} by {}: {}", i.at, i.by, i.reason);
    }
    let f = &detail.feedback;
    if f.helpful + f.unhelpful + f.harmful + f.not_applicable > 0 {
        println!(
            "feedback     helpful {}, unhelpful {}, harmful {}, not applicable {}",
            f.helpful, f.unhelpful, f.harmful, f.not_applicable
        );
    }
    for edge in &detail.edges {
        println!(
            "edge         {} {} {}: {}",
            edge.direction, edge.kind, edge.other, edge.other_statement
        );
    }
    Ok(())
}

fn debug_write_loop(store: &Store, actor: &Actor, count: Option<u64>) -> Result<()> {
    let scope: Scope = "project:crash-test".parse()?;
    let mut stdout = io::stdout().lock();
    let mut i = 0u64;
    while count.is_none_or(|n| i < n) {
        let padding = "x".repeat((i % 50) as usize);
        let data = ClaimData::new(
            ClaimKind::Fact,
            format!("crash test write {i} {padding}"),
            scope.clone(),
        );
        let receipt = store.remember(actor, Remember::new(data))?;
        let claim = receipt.claim.expect("remember returns a claim");
        writeln!(stdout, "ack {} {claim}", receipt.offset)?;
        stdout.flush()?;
        i += 1;
    }
    Ok(())
}

struct Output {
    json: bool,
}

impl Output {
    fn print_json(&self, value: &impl Serialize) -> Result<()> {
        println!("{}", serde_json::to_string_pretty(value)?);
        Ok(())
    }

    fn receipt(&self, receipt: &Receipt, verb: &str) -> Result<()> {
        if self.json {
            return self.print_json(receipt);
        }
        if receipt.replayed {
            println!("already {verb} (offset {})", receipt.offset);
        } else {
            println!("{verb} (offset {})", receipt.offset);
        }
        Ok(())
    }
}
