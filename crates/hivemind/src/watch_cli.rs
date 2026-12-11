use std::io::{self, Write};
use std::net::IpAddr;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use clap::Args;
use hivemind::client::{Client, default_daemon_bin};
use hivemind::protocol::Hello;
use hivemind::service::{DEFAULT_WATCH_LIMIT, MAX_WATCH_LIMIT, MAX_WATCH_WAIT_MS};
use hivemind_core::{Actor, ClaimKind, Scope};
use reqwest::Url;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

#[derive(Args, Debug)]
pub(super) struct WatchArgs {
    /// First offset to read, inclusive. Defaults to the log end, or 0 with --catch-up.
    #[arg(long)]
    from: Option<u64>,
    /// Require this store identity when resuming a saved next_offset.
    #[arg(long)]
    store_id: Option<String>,
    /// Only changes for claims in this scope, e.g. project:acme/api.
    #[arg(long)]
    scope: Option<Scope>,
    /// Only changes for claims of this kind, e.g. decision or handoff.
    #[arg(long)]
    kind: Option<ClaimKind>,
    /// Only events whose primary claim matches this ID or unique prefix.
    #[arg(long)]
    claim: Option<String>,
    /// Maximum events per page (1 to 256).
    #[arg(long, default_value_t = DEFAULT_WATCH_LIMIT)]
    limit: usize,
    /// Maximum wait for each page, in milliseconds (0 to 20000). Use 0 with --once to poll.
    #[arg(long, default_value_t = MAX_WATCH_WAIT_MS, default_value_if("catch_up", "true", "0"))]
    wait_ms: u64,
    /// Return after one page, including an empty page on timeout.
    #[arg(long)]
    once: bool,
    /// Read all pages up to the log end observed on connection, then exit without waiting.
    #[arg(long, conflicts_with = "once")]
    catch_up: bool,
    /// Shared server base URL. Set HIVEMIND_TOKEN for a fixed bearer, or
    /// HIVEMIND_OAUTH_CLIENT_SECRET for automatic token renewal. Override the
    /// default hivemind-cli client with HIVEMIND_OAUTH_CLIENT_ID.
    #[arg(long)]
    remote: Option<String>,
    /// Remote tenant [default: default].
    #[arg(long, requires = "remote")]
    tenant: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct Page {
    store_id: String,
    events: Vec<EventRow>,
    next_offset: u64,
    head_offset: u64,
}

#[derive(Deserialize, Serialize)]
struct EventRow {
    offset: u64,
    event: Value,
}

pub(super) fn run(
    dir: Option<&Path>,
    args: &WatchArgs,
    json_pages: bool,
    actor: &Actor,
) -> Result<()> {
    ensure!(
        (1..=MAX_WATCH_LIMIT).contains(&args.limit),
        "--limit must be 1 to {MAX_WATCH_LIMIT}"
    );
    ensure!(
        args.wait_ms <= MAX_WATCH_WAIT_MS,
        "--wait-ms must be 0 to {MAX_WATCH_WAIT_MS}"
    );
    ensure!(
        args.wait_ms > 0 || args.once || args.catch_up,
        "use --once or --catch-up for immediate reads, or set --wait-ms above zero to stream"
    );
    ensure!(
        !args.catch_up || args.wait_ms == 0,
        "--catch-up requires --wait-ms 0"
    );
    if let Some(base) = &args.remote {
        return run_remote(base, args, json_pages, actor.session.as_deref());
    }
    let dir = match dir {
        Some(dir) => dir.to_owned(),
        None => super::default_dir()?,
    };
    let mut daemon = Client::connect_or_spawn(&dir, &default_daemon_bin())?;
    let hello = daemon.hello.clone();
    let actor = super::actor_params(actor);
    follow(args, json_pages, hello, |from, store_id| {
        let params = json!({
            "from": from,
            "store_id": store_id,
            "actor": actor,
            "limit": args.limit,
            "wait_ms": args.wait_ms,
            "filter": {
                "scopes": args.scope.as_ref().map(std::slice::from_ref),
                "kinds": args.kind.as_ref().map(std::slice::from_ref),
                "claims": args.claim.as_ref().map(std::slice::from_ref),
            },
        });
        Ok(serde_json::from_value(
            daemon.call("watch_changes", params)?,
        )?)
    })
}

fn follow(
    args: &WatchArgs,
    json_pages: bool,
    hello: Hello,
    mut read_page: impl FnMut(u64, &str) -> Result<Page>,
) -> Result<()> {
    ensure!(
        args.store_id
            .as_ref()
            .is_none_or(|id| *id == hello.store_id),
        "saved cursor belongs to a different store"
    );
    let mut from = args
        .from
        .unwrap_or(if args.catch_up { 0 } else { hello.next_offset });
    ensure!(
        !args.catch_up || from <= hello.next_offset,
        "watch cursor {from} is ahead of the store head {}",
        hello.next_offset
    );
    eprintln!("watching store {} from offset {from}", hello.store_id);
    let mut out = io::stdout().lock();
    loop {
        let mut page = read_page(from, &hello.store_id).with_context(|| {
            format!(
                "watch stopped at --from {from} --store-id {}",
                hello.store_id
            )
        })?;
        ensure!(
            page.store_id == hello.store_id,
            "store identity changed during watch"
        );
        ensure!(
            (from..=page.head_offset).contains(&page.next_offset)
                && (page.next_offset > from || from == page.head_offset),
            "invalid watch cursor in server response"
        );
        let mut next_row = from;
        for row in &page.events {
            ensure!(
                (next_row..page.next_offset).contains(&row.offset) && row.event.is_object(),
                "invalid watch event in server response"
            );
            next_row = row.offset + 1;
        }
        if args.catch_up {
            ensure!(
                page.head_offset >= hello.next_offset,
                "store head moved backwards during catch-up"
            );
            // A concurrent append can land on the final page. Leave it for
            // the next run and keep the server's observed head visible.
            if page.next_offset > hello.next_offset {
                page.events.retain(|row| row.offset < hello.next_offset);
                page.next_offset = hello.next_offset;
            }
        }
        if json_pages {
            write_line(&mut out, &page)?;
        } else {
            for row in &page.events {
                write_line(&mut out, row)?;
            }
        }
        if args.once || (args.catch_up && page.next_offset == hello.next_offset) {
            return Ok(());
        }
        from = page.next_offset;
    }
}

fn write_line(out: &mut impl Write, value: &impl Serialize) -> Result<()> {
    serde_json::to_writer(&mut *out, value)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}

fn remote_base(raw: &str) -> Result<Url> {
    let mut url = Url::parse(raw).map_err(|_| anyhow!("invalid --remote server URL"))?;
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "supply a --remote base URL without credentials, query parameters or a fragment"
    );
    let host = url
        .host_str()
        .ok_or_else(|| anyhow!("--remote requires a server hostname"))?;
    let loopback = host == "localhost"
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && loopback),
        "--remote requires HTTPS or a loopback HTTP address"
    );
    url.path_segments_mut()
        .map_err(|_| anyhow!("invalid --remote base URL"))?
        .pop_if_empty()
        .push("");
    Ok(url)
}

fn run_remote(raw: &str, args: &WatchArgs, json_pages: bool, session: Option<&str>) -> Result<()> {
    let base = remote_base(raw)?;
    let tenant = args.tenant.as_deref().unwrap_or("default");
    hivemind::tenant::validate_tenant_id(tenant)?;
    let tenant_base = base.join(&format!("v1/tenants/{tenant}/"))?;
    let mut builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none());
    if base.scheme() == "http" {
        // A loopback bearer must stay on this machine even if HTTP_PROXY is set.
        builder = builder.no_proxy();
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let client = builder.build()?;
    let mut auth = runtime.block_on(WatchAuth::new(&client, &base))?;
    let hello = runtime.block_on(remote_get(&client, tenant_base.join("hello")?, &mut auth))?;
    let mut watch = tenant_base.join("watch")?;
    {
        let mut query = watch.query_pairs_mut();
        query
            .append_pair("limit", &args.limit.to_string())
            .append_pair("wait_ms", &args.wait_ms.to_string());
        if let Some(scope) = &args.scope {
            query.append_pair("scope", &scope.to_string());
        }
        if let Some(kind) = &args.kind {
            query.append_pair("kind", &kind.to_string());
        }
        if let Some(claim) = &args.claim {
            query.append_pair("claim", claim);
        }
        if let Some(session) = session {
            query.append_pair("session", session);
        }
    }
    follow(args, json_pages, hello, |from, id| {
        let mut url = watch.clone();
        url.query_pairs_mut()
            .append_pair("from", &from.to_string())
            .append_pair("store_id", id);
        runtime.block_on(remote_get(&client, url, &mut auth))
    })
}

struct WatchAuth {
    token: String,
    machine: Option<MachineCredentials>,
}

struct MachineCredentials {
    endpoint: Url,
    id: String,
    secret: String,
}

fn credential_env(name: &str) -> Result<Option<String>> {
    match std::env::var(name) {
        Ok(value) => {
            ensure!(!value.trim().is_empty(), "{name} is empty");
            Ok(Some(value))
        }
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(_) => anyhow::bail!("{name} must contain valid UTF-8"),
    }
}

impl WatchAuth {
    async fn new(client: &reqwest::Client, base: &Url) -> Result<Self> {
        if let Some(token) = credential_env("HIVEMIND_TOKEN")? {
            return Ok(Self {
                token,
                machine: None,
            });
        }
        let machine = MachineCredentials {
            endpoint: base.join("oauth/token")?,
            id: credential_env("HIVEMIND_OAUTH_CLIENT_ID")?
                .unwrap_or_else(|| "hivemind-cli".to_owned()),
            secret: credential_env("HIVEMIND_OAUTH_CLIENT_SECRET")?
                .context("set HIVEMIND_TOKEN or HIVEMIND_OAUTH_CLIENT_SECRET for --remote")?,
        };
        let token = machine.exchange(client).await?;
        Ok(Self {
            token,
            machine: Some(machine),
        })
    }
}

impl MachineCredentials {
    async fn exchange(&self, client: &reqwest::Client) -> Result<String> {
        #[derive(Deserialize)]
        struct TokenResponse {
            access_token: String,
            token_type: String,
        }
        let request = client.post(self.endpoint.clone()).form(&[
            ("grant_type", "client_credentials"),
            ("scope", "hivemind"),
            ("client_id", self.id.as_str()),
            ("client_secret", self.secret.as_str()),
        ]);
        let response = send(request).await?;
        let status = response.status();
        ensure!(
            status.is_success(),
            "OAuth token endpoint returned HTTP {status}"
        );
        let grant: TokenResponse = response
            .json()
            .await
            .map_err(|_| anyhow!("invalid OAuth token response"))?;
        ensure!(
            grant.token_type.eq_ignore_ascii_case("bearer")
                && !grant.access_token.trim().is_empty(),
            "OAuth token endpoint did not return a bearer token"
        );
        Ok(grant.access_token)
    }
}

async fn send(request: reqwest::RequestBuilder) -> Result<reqwest::Response> {
    request
        .send()
        .await
        .map_err(reqwest::Error::without_url)
        .context("contacting remote watch service")
}

async fn remote_get<T: DeserializeOwned>(
    client: &reqwest::Client,
    url: Url,
    auth: &mut WatchAuth,
) -> Result<T> {
    let get = |token: &str| client.get(url.clone()).bearer_auth(token);
    let mut response = send(get(&auth.token)).await?;
    if response.status() == reqwest::StatusCode::UNAUTHORIZED
        && let Some(machine) = &auth.machine
    {
        auth.token = machine.exchange(client).await?;
        response = send(get(&auth.token)).await?;
    }
    let status = response.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        anyhow::bail!(
            "remote endpoint returned HTTP 404. Check the base URL, tenant and server version for watch support"
        );
    }
    ensure!(status.is_success(), "remote service returned HTTP {status}");
    response
        .json()
        .await
        .map_err(|_| anyhow!("invalid response from remote watch service"))
}
