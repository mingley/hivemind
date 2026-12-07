//! gRPC shared-service surface (M5).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result};
use hivemind_engine::{Durability, Options, Store};
use serde_json::{Value, json};
use tonic::{Request, Response, Status};
use tracing::info;

use crate::access::TenantAccess;
use crate::embedder::EmbedderArgs;
use crate::oauth::OAuthState;
use crate::ratelimit::{self, RateClass, RateLimiter};
use crate::service::Service;
use crate::sync;
use crate::tenant::{self, ensure_tenant_dir};

pub mod pb {
    tonic::include_proto!("hivemind.v1");
}

use pb::hivemind_server::{Hivemind, HivemindServer};
use pb::{
    ChangesSinceRequest, ChangesSinceResponse, HelloRequest, HelloResponse, RpcRequest,
    RpcResponse, WatchChangesRequest, WatchChangesResponse,
};

pub type SharedStores = Arc<Mutex<HashMap<String, Arc<Service>>>>;

#[derive(Clone)]
struct GrpcState {
    access: TenantAccess,
    root: PathBuf,
    token: String,
    oauth: OAuthState,
    limiter: Arc<RateLimiter>,
    durability: Durability,
    stores: Arc<Mutex<HashMap<String, Arc<Service>>>>,
    embedder: EmbedderArgs,
}

impl std::fmt::Debug for GrpcState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GrpcState")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub struct GrpcArgs {
    pub stores: Option<SharedStores>,
    pub access: TenantAccess,
    pub root: PathBuf,
    pub listen: SocketAddr,
    pub token: String,
    pub oauth: OAuthState,
    pub limiter: Arc<RateLimiter>,
    pub no_fsync: bool,
    pub embedder: EmbedderArgs,
}

pub async fn serve(args: GrpcArgs) -> Result<()> {
    crate::obs::init_tracing();
    let state = GrpcState {
        access: args.access,
        root: args.root.clone(),
        token: args.token,
        oauth: args.oauth,
        limiter: args.limiter,
        durability: if args.no_fsync {
            Durability::NoFsync
        } else {
            Durability::Fsync
        },
        stores: args.stores.unwrap_or_default(),
        embedder: args.embedder,
    };
    let svc = HivemindServer::new(state);
    info!(%args.listen, "hivemind gRPC service listening");
    tonic::transport::Server::builder()
        .add_service(svc)
        .serve(args.listen)
        .await
        .with_context(|| format!("grpc serve {}", args.listen))?;
    Ok(())
}

#[tonic::async_trait]
impl Hivemind for GrpcState {
    async fn hello(
        &self,
        request: Request<HelloRequest>,
    ) -> Result<Response<HelloResponse>, Status> {
        let identity = self.authorize(&request)?;
        let tenant = request.into_inner().tenant;
        self.check_access(&identity, &tenant)?;
        let service = self.service_for(&tenant)?;
        let json =
            serde_json::to_string(&service.hello()).map_err(|e| Status::internal(e.to_string()))?;
        Ok(Response::new(HelloResponse { json }))
    }

    async fn rpc(&self, request: Request<RpcRequest>) -> Result<Response<RpcResponse>, Status> {
        let identity = self.authorize(&request)?;
        let inner = request.into_inner();
        self.check_access(&identity, &inner.tenant)?;
        let service = self.service_for(&inner.tenant)?;
        let params: Value = if inner.params_json.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&inner.params_json)
                .map_err(|e| Status::invalid_argument(format!("params_json: {e}")))?
        };
        let value = service
            .dispatch_async_with_principal(&inner.method, params, Some(&identity.principal))
            .await
            .map_err(|e| match e.downcast_ref::<hivemind_engine::Error>() {
                Some(hivemind_engine::Error::EntityExists { .. }) => {
                    Status::already_exists(e.to_string())
                }
                _ => Status::invalid_argument(e.to_string()),
            })?;
        let json = serde_json::to_string(&value).map_err(|e| Status::internal(e.to_string()))?;
        Ok(Response::new(RpcResponse { json }))
    }

    async fn changes_since(
        &self,
        request: Request<ChangesSinceRequest>,
    ) -> Result<Response<ChangesSinceResponse>, Status> {
        let identity = self.authorize(&request)?;
        let inner = request.into_inner();
        self.check_access(&identity, &inner.tenant)?;
        let service = self.service_for(&inner.tenant)?;
        let limit = if inner.limit == 0 {
            100
        } else {
            inner.limit as usize
        };
        let value = service
            .dispatch_async_with_principal(
                "changes_since",
                json!({ "from": inner.from, "limit": limit }),
                Some(&identity.principal),
            )
            .await
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let json = serde_json::to_string(&value).map_err(|e| Status::internal(e.to_string()))?;
        Ok(Response::new(ChangesSinceResponse { json }))
    }

    async fn watch_changes(
        &self,
        request: Request<WatchChangesRequest>,
    ) -> Result<Response<WatchChangesResponse>, Status> {
        let identity = self.authorize(&request)?;
        let q = request.into_inner();
        self.check_access(&identity, &q.tenant)?;
        let service = self.service_for(&q.tenant)?;
        let params = json!({
            "from": q.from, "limit": (q.limit != 0).then_some(q.limit),
            "wait_ms": q.wait_ms, "store_id": (!q.store_id.is_empty()).then_some(q.store_id),
            "actor": {"session": (!q.session.is_empty()).then_some(q.session)},
            "filter": {
                "scopes": (!q.scopes.is_empty()).then_some(q.scopes),
                "kinds": (!q.kinds.is_empty()).then_some(q.kinds),
                "claims": (!q.claims.is_empty()).then_some(q.claims),
            },
        });
        let page = service
            .dispatch_async_with_principal("watch_changes", params, Some(&identity.principal))
            .await
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let json = serde_json::to_string(&page).map_err(|e| Status::internal(e.to_string()))?;
        Ok(Response::new(WatchChangesResponse { json }))
    }
}

impl GrpcState {
    fn check_access(
        &self,
        identity: &crate::oauth::AuthIdentity,
        tenant: &str,
    ) -> Result<(), Status> {
        tenant::validate_tenant_id(tenant).map_err(|e| Status::invalid_argument(e.to_string()))?;
        if !self.access.allows(identity, tenant) {
            return Err(Status::permission_denied("tenant access denied"));
        }
        Ok(())
    }

    fn authorize<T>(&self, request: &Request<T>) -> Result<crate::oauth::AuthIdentity, Status> {
        let header = request
            .metadata()
            .get("authorization")
            .and_then(|v| v.to_str().ok());
        let token =
            sync::bearer_token(header).map_err(|e| Status::unauthenticated(e.to_string()))?;
        let identity = self
            .oauth
            .authenticate(token, &self.token)
            .map_err(|e| Status::unauthenticated(e.to_string()))?;
        let ip = request
            .remote_addr()
            .map(|addr| addr.ip().to_string())
            .unwrap_or_else(|| "unknown".into());
        let key = ratelimit::peer_key(&ip, &identity.principal);
        if let Err(limited) = self.limiter.check(RateClass::Rpc, &key) {
            return Err(Status::resource_exhausted(format!(
                "rate_limited; retry_after_secs={}",
                limited.retry_after_secs
            )));
        }
        Ok(identity)
    }

    fn service_for(&self, tenant: &str) -> Result<Arc<Service>, Status> {
        tenant::validate_tenant_id(tenant).map_err(|e| Status::invalid_argument(e.to_string()))?;
        // Hold the registry lock through open so concurrent first requests
        // cannot race for the same store's exclusive filesystem lock.
        let mut guard = self
            .stores
            .lock()
            .map_err(|_| Status::internal("lock poisoned"))?;
        if let Some(svc) = guard.get(tenant) {
            return Ok(svc.clone());
        }
        let dir =
            ensure_tenant_dir(&self.root, tenant).map_err(|e| Status::internal(e.to_string()))?;
        let options = Options {
            durability: self.durability,
            ..Options::default()
        }
        .with_env_overrides()
        .map_err(|e| Status::internal(e.to_string()))?;
        let store = Store::open(&dir, options).map_err(|e| Status::internal(e.to_string()))?;
        self.embedder
            .apply(&store)
            .map_err(|e| Status::internal(e.to_string()))?;
        let service = Arc::new(Service::shared(store));
        guard.insert(tenant.to_owned(), service.clone());
        Ok(service)
    }
}
