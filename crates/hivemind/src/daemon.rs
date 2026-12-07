//! `hivemindd`: owns a store and serves the Unix-socket protocol.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write as _};
use std::net::SocketAddr;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use axum::extract::State as AxumState;
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response as HttpResponse};
use axum::routing::{get, post};
use axum::{Json, Router};
use clap::Parser;
use hivemind_engine::{Durability, Options, Store};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::{StreamableHttpServerConfig, StreamableHttpService};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufRead, AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tracing::{info, warn};

use crate::embedder::EmbedderArgs;
use crate::mcp::HiveMcp;
use crate::oauth::AuthIdentity;
use crate::protocol::{self, RUN_DIR, Request, Response};
use crate::service::Service;
use crate::sync;

const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const PARTIAL_FRAME_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_MCP_HTTP_TOKEN_FILE: &str = "mcp-http.token";

#[derive(Clone, Parser, Debug)]
#[command(name = "hivemindd", version, about = "hivemind store daemon")]
pub struct DaemonArgs {
    /// Store directory [default: ~/.hivemind/store].
    #[arg(long, env = "HIVEMIND_DIR")]
    pub dir: Option<PathBuf>,
    /// Seconds with no clients before exit. 0 disables idle exit.
    #[arg(long, env = "HIVEMIND_IDLE_TIMEOUT", default_value_t = 600)]
    pub idle_timeout: u64,
    /// Optional loopback-only Streamable HTTP `/mcp` + `/rpc` listener (e.g. 127.0.0.1:8787)
    /// for SSH reverse-tunneled dev environments sharing this store.
    #[arg(long, env = "HIVEMIND_MCP_HTTP")]
    pub mcp_http: Option<SocketAddr>,
    /// Bearer token file (`0600`) for `--mcp-http` [default: <dir>/mcp-http.token].
    #[arg(long, env = "HIVEMIND_MCP_HTTP_TOKEN_FILE")]
    pub mcp_http_token_file: Option<PathBuf>,
    /// Skip fsync (tests/benchmarks only).
    #[arg(long, hide = true)]
    pub no_fsync: bool,
    /// Stay in the foreground (default). Background spawners redirect stdio.
    #[arg(long, default_value_t = true)]
    pub foreground: bool,
    /// Spawned in a detached process group; ignore SIGHUP so terminal close
    /// does not tear down the shared daemon for other sessions.
    #[arg(long, hide = true)]
    pub detached: bool,
    #[command(flatten)]
    pub embedder: EmbedderArgs,
}

pub fn main_from_env() -> Result<()> {
    let args = DaemonArgs::parse();
    run(args)
}

pub fn run(args: DaemonArgs) -> Result<()> {
    crate::obs::init_tracing();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(32)
        .enable_all()
        .build()?;
    let result = runtime.block_on(serve(args));
    // The accept loop has already drained in-flight responses for DRAIN_TIMEOUT.
    runtime.shutdown_background();
    result
}

async fn serve(args: DaemonArgs) -> Result<()> {
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    // Registering a receiver replaces SIGHUP's terminating default action.
    // Detached daemons absorb terminal hangups for as long as they live.
    let _hangup = args
        .detached
        .then(|| signal(SignalKind::hangup()))
        .transpose()?;

    let dir = match args.dir {
        Some(d) => d,
        None => default_dir()?,
    };
    if let Some(addr) = args.mcp_http {
        validate_loopback_mcp_addr(addr)?;
    }
    let durability = if args.no_fsync {
        Durability::NoFsync
    } else {
        Durability::Fsync
    };
    let options = Options {
        durability,
        ..Options::default()
    }
    .with_env_overrides()
    .context("HIVEMIND_EVENT_CODEC")?;
    let store =
        Store::open(&dir, options).with_context(|| format!("open store {}", dir.display()))?;
    args.embedder
        .apply(&store)
        .context("attach optional embedder")?;
    let service = Arc::new(Service::new(store));
    let run_dir = dir.join(RUN_DIR);
    fs::create_dir_all(&run_dir)?;
    let mut perms = fs::metadata(&run_dir)?.permissions();
    perms.set_mode(0o700);
    fs::set_permissions(&run_dir, perms)?;

    let sock_path = protocol::socket_path(&dir);
    // Stale socket from a previous crash: safe to remove now that we hold LOCK.
    match fs::remove_file(&sock_path) {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err).context("remove stale socket"),
    }
    let listener =
        UnixListener::bind(&sock_path).with_context(|| format!("bind {}", sock_path.display()))?;
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))?;
    // Ensure the socket file is removed when we exit.
    let _guard = SocketGuard(sock_path.clone());

    let (shutdown, mut stopping) = watch::channel(false);
    let (clients, activity) = watch::channel(0usize);
    let mut handlers = JoinSet::new();
    if let Some(addr) = args.mcp_http {
        let token_path = args
            .mcp_http_token_file
            .clone()
            .unwrap_or_else(|| dir.join(DEFAULT_MCP_HTTP_TOKEN_FILE));
        let token = load_or_create_mcp_token(&token_path)
            .with_context(|| format!("prepare mcp-http token {}", token_path.display()))?;
        let principal = std::env::var("HIVEMIND_PRINCIPAL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| std::env::var("USER").ok().filter(|s| !s.trim().is_empty()))
            .unwrap_or_else(|| "local".into());
        let http = tokio::net::TcpListener::bind(addr)
            .await
            .with_context(|| format!("bind mcp-http {addr}"))?;
        let bound = http.local_addr()?;
        let app = loopback_router(bound, token, principal, service.clone(), clients.clone());
        let mut stop = shutdown.subscribe();
        handlers.spawn(async move {
            let done = async move {
                let _ = stop.wait_for(|&s| s).await;
            };
            if let Err(err) = axum::serve(http, app).with_graceful_shutdown(done).await {
                warn!("mcp-http server error: {err:#}");
            }
        });
        info!(mcp_http = %bound, token_file = %token_path.display(), "hivemindd loopback MCP HTTP ready");
    }

    info!(
        store = %dir.display(),
        socket = %sock_path.display(),
        idle_timeout = args.idle_timeout,
        detached = args.detached,
        "hivemindd ready"
    );

    let idle = idle_for(activity, Duration::from_secs(args.idle_timeout));
    tokio::pin!(idle);
    let result = loop {
        tokio::select! {
            _ = terminate.recv() => break Ok(()),
            _ = interrupt.recv() => break Ok(()),
            _ = stopping.changed() => break Ok(()),
            _ = &mut idle, if args.idle_timeout > 0 => {
                info!("idle timeout; exiting");
                break Ok(());
            }
            Some(result) = handlers.join_next(), if !handlers.is_empty() => {
                if let Err(err) = result {
                    warn!("daemon handler exited: {err}");
                }
            }
            accepted = listener.accept() => {
                let (stream, _) = match accepted {
                    Ok(connection) => connection,
                    Err(err) => break Err(err).context("accept"),
                };
                let guard = ClientGuard::new(&clients);
                let service = service.clone();
                let shutdown = shutdown.clone();
                handlers.spawn(async move {
                    let _guard = guard;
                    if let Err(err) = handle_client(stream, service, shutdown).await {
                        warn!("client error: {err:#}");
                    }
                });
            }
        }
    };
    drop(listener);
    shutdown.send_replace(true);
    let _ = timeout(DRAIN_TIMEOUT, async {
        while handlers.join_next().await.is_some() {}
    })
    .await;
    result
}

struct ClientGuard(watch::Sender<usize>);

impl ClientGuard {
    fn new(clients: &watch::Sender<usize>) -> Self {
        clients.send_modify(|n| *n += 1);
        Self(clients.clone())
    }
}

impl Drop for ClientGuard {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
    }
}

async fn idle_for(mut clients: watch::Receiver<usize>, duration: Duration) {
    while clients.wait_for(|&n| n == 0).await.is_ok() {
        // Any connect/disconnect starts a fresh idle interval, including a
        // short-lived request that completes before this task sees the connect.
        if !matches!(timeout(duration, clients.changed()).await, Ok(Ok(()))) {
            return;
        }
    }
}

async fn handle_client(
    stream: UnixStream,
    service: Arc<Service>,
    shutdown: watch::Sender<bool>,
) -> Result<()> {
    let mut stopping = shutdown.subscribe();
    let mut io = BufReader::new(stream);
    let mut line = String::new();
    loop {
        line.clear();
        let n = tokio::select! {
            _ = stopping.wait_for(|&stop| stop) => return Ok(()),
            n = read_frame(&mut io, &mut line, PARTIAL_FRAME_TIMEOUT) => n?,
        };
        if n == 0 {
            return Ok(());
        }
        let response = match serde_json::from_str::<Request>(&line) {
            Err(err) => Response::err(0, "invalid", format!("bad request: {err}")),
            Ok(req) if req.method == "shutdown" => {
                shutdown.send_replace(true);
                write_response(
                    io.get_mut(),
                    &Response::ok(req.id, serde_json::json!({"stopping": true})),
                )
                .await?;
                return Ok(());
            }
            Ok(req) if req.method == "watch_changes" => tokio::select! {
                _ = stopping.wait_for(|&stop| stop) => return Ok(()),
                response = dispatch_request(service.clone(), req, None) => response,
            },
            Ok(req) => dispatch_request(service.clone(), req, None).await,
        };
        write_response(io.get_mut(), &response).await?;
    }
}

async fn read_frame(
    reader: &mut (impl AsyncBufRead + Unpin),
    line: &mut String,
    partial_timeout: Duration,
) -> Result<usize> {
    // A connected agent can stay idle indefinitely. Once the first byte
    // arrives, the entire frame shares one deadline, even for trickled input.
    if reader.fill_buf().await?.is_empty() {
        return Ok(0);
    }
    Ok(timeout(partial_timeout, reader.read_line(line))
        .await
        .context("timed out reading partial request")??)
}

async fn write_response(writer: &mut UnixStream, resp: &Response) -> Result<()> {
    let mut bytes = serde_json::to_vec(resp)?;
    bytes.push(b'\n');
    timeout(WRITE_TIMEOUT, writer.write_all(&bytes))
        .await
        .context("timed out writing response")??;
    Ok(())
}

async fn dispatch_request(
    service: Arc<Service>,
    req: Request,
    principal: Option<String>,
) -> Response {
    let id = req.id;
    let result = match req.method.as_str() {
        // Every fresh socket sends a handshake. It only reads the published head.
        "hello" | "ping" => return Response::ok(id, service.hello()),
        "watch_changes" => {
            service
                .dispatch_async_with_principal(&req.method, req.params, principal.as_deref())
                .await
        }
        "backup" => {
            let Some(dest) = req
                .params
                .get("dest")
                .and_then(|v| v.as_str())
                .map(PathBuf::from)
            else {
                return Response::err(id, "invalid", "backup requires `dest` path");
            };
            tokio::task::spawn_blocking(move || {
                Ok(serde_json::to_value(
                    service.store().backup_segments(&dest)?,
                )?)
            })
            .await
            .unwrap_or_else(|err| Err(err.into()))
        }
        _ => match service
            .wait_for_async_read(&req.method, &req.params, principal.as_deref())
            .await
        {
            Ok(()) => tokio::task::spawn_blocking(move || {
                service.dispatch_with_principal(&req.method, req.params, principal.as_deref())
            })
            .await
            .unwrap_or_else(|err| Err(err.into())),
            Err(err) => Err(err),
        },
    };
    match result {
        Ok(result) => Response {
            id,
            ok: true,
            result: Some(result),
            error: None,
        },
        Err(err) => Response::err(id, classify(&err), format!("{err:#}")),
    }
}

fn classify(err: &anyhow::Error) -> &'static str {
    if matches!(
        err.downcast_ref::<hivemind_engine::Error>(),
        Some(hivemind_engine::Error::EntityExists { .. })
    ) {
        return "conflict";
    }
    let msg = format!("{err:#}");
    if msg.contains("not found") {
        "not_found"
    } else if msg.contains("conflict") {
        "conflict"
    } else if msg.contains("timed out") {
        "timeout"
    } else if msg.contains("secret") {
        "secret"
    } else {
        "error"
    }
}

fn default_dir() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").ok_or_else(|| anyhow!("set HOME or pass --dir"))?;
    Ok(PathBuf::from(home).join(".hivemind").join("store"))
}

struct SocketGuard(PathBuf);

impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub fn validate_loopback_mcp_addr(addr: SocketAddr) -> Result<()> {
    if !addr.ip().is_loopback() {
        bail!(
            "--mcp-http on hivemindd only accepts loopback addresses (127.0.0.1 / ::1), got {addr}; use `hivemind serve` for network listeners"
        );
    }
    Ok(())
}

pub fn load_or_create_mcp_token(path: &Path) -> Result<String> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            bail!("refusing symlink mcp-http token file {}", path.display());
        }
        let existing = fs::read_to_string(path)?;
        let trimmed = existing.trim();
        if trimmed.len() >= 32 && !trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
            return Ok(trimmed.to_owned());
        }
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw).map_err(|e| anyhow!("generate mcp-http token: {e}"))?;
    let mut token = String::with_capacity(64);
    for b in raw {
        use std::fmt::Write as _;
        let _ = write!(token, "{b:02x}");
    }
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    let write_res = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(token.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_res?;
    Ok(token)
}

struct LoopbackHttpState {
    token_sha256: [u8; 32],
    principal: String,
    service: Arc<Service>,
    clients: watch::Sender<usize>,
}

fn loopback_router(
    bound: SocketAddr,
    token: String,
    principal: String,
    service: Arc<Service>,
    clients: watch::Sender<usize>,
) -> Router {
    let state = Arc::new(LoopbackHttpState {
        token_sha256: Sha256::digest(token.as_bytes()).into(),
        principal: principal.clone(),
        service: service.clone(),
        clients,
    });

    let mcp = StreamableHttpService::new(
        {
            let service = Arc::clone(&service);
            let principal = principal.clone();
            move || {
                Ok(HiveMcp::from_service_with_principal(
                    Arc::clone(&service),
                    principal.clone(),
                ))
            }
        },
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default().with_allowed_hosts([
            "localhost".to_owned(),
            "127.0.0.1".to_owned(),
            "::1".to_owned(),
            "[::1]".to_owned(),
            bound.ip().to_string(),
            format!("{}:{}", bound.ip(), bound.port()),
            format!("localhost:{}", bound.port()),
            format!("127.0.0.1:{}", bound.port()),
            format!("[::1]:{}", bound.port()),
        ]),
    );

    let protected = Router::new()
        .route("/rpc", post(loopback_rpc))
        .nest_service("/mcp", mcp)
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            require_loopback_bearer,
        ));

    Router::new()
        .route("/health", get(loopback_health))
        .merge(protected)
        .with_state(state)
}

async fn loopback_health(AxumState(state): AxumState<Arc<LoopbackHttpState>>) -> impl IntoResponse {
    let hello = state.service.hello();
    Json(serde_json::json!({
        "ok": true,
        "protocol": "hivemind-loopback-mcp-v1",
        "version": hello.version,
        "store_id": hello.store_id,
        "next_offset": hello.next_offset,
    }))
}

async fn require_loopback_bearer(
    AxumState(state): AxumState<Arc<LoopbackHttpState>>,
    headers: HeaderMap,
    mut request: axum::extract::Request,
    next: Next,
) -> HttpResponse {
    let raw_auth = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let Ok(provided) = sync::bearer_token(raw_auth) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error": "missing or invalid bearer token"})),
        )
            .into_response();
    };
    let provided_sha: [u8; 32] = Sha256::digest(provided.as_bytes()).into();
    // Constant-time 32-byte digest comparison (no early exit).
    let mut diff = 0u8;
    for (a, b) in provided_sha.iter().zip(state.token_sha256.iter()) {
        diff |= a ^ b;
    }
    if diff != 0 {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error": "invalid bearer token"})),
        )
            .into_response();
    }

    let _guard = ClientGuard::new(&state.clients);
    request.extensions_mut().insert(AuthIdentity {
        principal: state.principal.clone(),
        bootstrap: false,
    });
    next.run(request).await
}

async fn loopback_rpc(
    AxumState(state): AxumState<Arc<LoopbackHttpState>>,
    headers: HeaderMap,
    Json(req): Json<Request>,
) -> impl IntoResponse {
    let mut params = req.params;
    if let Some(obj) = params.as_object_mut() {
        let header_agent = headers
            .get("x-hivemind-agent")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 128 && !s.chars().any(char::is_control))
            .map(str::to_owned);
        let header_session = headers
            .get("x-hivemind-session")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 128 && !s.chars().any(char::is_control))
            .map(str::to_owned);
        if header_agent.is_some() || header_session.is_some() {
            let actor = obj.entry("actor").or_insert_with(|| serde_json::json!({}));
            if let Some(map) = actor.as_object_mut() {
                if let Some(agent) = header_agent {
                    map.entry("agent")
                        .or_insert(serde_json::Value::String(agent));
                }
                if let Some(session) = header_session {
                    map.entry("session")
                        .or_insert(serde_json::Value::String(session));
                }
            }
        }
    }
    Json(
        dispatch_request(
            state.service.clone(),
            Request { params, ..req },
            Some(state.principal.clone()),
        )
        .await,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frame_timeout_starts_only_after_the_first_byte() {
        let (mut writer, stream) = tokio::io::duplex(64);
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        let frame_timeout = Duration::from_millis(20);
        assert!(
            timeout(
                Duration::from_millis(50),
                read_frame(&mut reader, &mut line, frame_timeout)
            )
            .await
            .is_err()
        );
        writer.write_all(b"{").await.unwrap();
        let err = timeout(
            Duration::from_secs(2),
            read_frame(&mut reader, &mut line, frame_timeout),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("timed out reading partial request")
        );
    }
}
