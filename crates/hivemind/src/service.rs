//! Transport-independent handlers over a [`hivemind_engine::Store`].

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};
use base64::Engine as _;
use hivemind_core::applicability::Context;
use hivemind_core::{
    Actor, ActorKind, BlobHash, Citation, ClaimData, ClaimId, ClaimKind, EdgeKind, EvidenceRef,
    Method, Origin, Outcome, RetractReason, Scope, Timestamp, consumption_taints_session,
    session_taint_key,
};
use hivemind_engine::{BriefRequest, DEFAULT_EXPAND_TOP, Query, RecordedWindow, Store};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::protocol::{
    BRIEF_FILTERED, Hello, PROTOCOL, RECALL_BY_TIME, RECALL_LATEST, REMEMBER_IF_ABSENT_ABOUT,
    REMEMBER_WITH_LEASE,
};

mod feed;
pub use feed::{DEFAULT_WATCH_LIMIT, MAX_WATCH_LIMIT, MAX_WATCH_WAIT_MS};

const MIN_OFFSET_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ActorParams {
    pub principal: Option<String>,
    pub agent: Option<String>,
    pub session: Option<String>,
    #[serde(default)]
    pub human: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ChangesFilterParams {
    pub scopes: Option<Vec<Scope>>,
    pub claims: Option<Vec<String>>,
    pub kinds: Option<Vec<ClaimKind>>,
}

/// Shared service over an open store.
#[derive(Debug)]
pub struct Service {
    store: Arc<Store>,
    async_feed_reads: Arc<tokio::sync::Semaphore>,
    version: String,
    // A multi-tenant server has no client-owned checkout to read.
    local_workspace: bool,
    /// In-process session taint bits keyed by [`session_taint_key`].
    session_taint: Mutex<HashSet<String>>,
}

impl Service {
    pub fn new(store: Store) -> Self {
        Self {
            store: Arc::new(store),
            async_feed_reads: Arc::new(tokio::sync::Semaphore::new(8)),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            local_workspace: true,
            session_taint: Mutex::new(HashSet::new()),
        }
    }

    /// A tenant store reached through shared HTTP, MCP or gRPC.
    pub fn shared(store: Store) -> Self {
        Self {
            local_workspace: false,
            ..Self::new(store)
        }
    }

    pub(crate) fn has_local_workspace(&self) -> bool {
        self.local_workspace
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn hello(&self) -> Hello {
        Hello {
            protocol: PROTOCOL.to_owned(),
            version: self.version.clone(),
            store_id: self.store.manifest().store_id.clone(),
            next_offset: self.store.next_offset(),
        }
    }

    pub fn dispatch(&self, method: &str, params: Value) -> Result<Value> {
        self.dispatch_with_principal(method, params, None)
    }

    /// Async transports park idle change-feed requests until the applied offset advances.
    pub async fn dispatch_async_with_principal(
        &self,
        method: &str,
        params: Value,
        principal: Option<&str>,
    ) -> Result<Value> {
        if method == "watch_changes" {
            self.watch_changes_async(force_actor_principal(params, principal))
                .await
        } else {
            self.wait_for_async_read(method, &params, principal).await?;
            self.dispatch_with_principal(method, params, principal)
        }
    }

    /// Park a future-offset read without occupying a runtime or blocking-pool
    /// worker needed by the writer. The ordinary read path rechecks the head.
    pub(crate) async fn wait_for_async_read(
        &self,
        method: &str,
        params: &Value,
        principal: Option<&str>,
    ) -> Result<()> {
        let Some(min) = params.get("min_offset").and_then(Value::as_u64) else {
            return Ok(());
        };
        if !matches!(
            method,
            "recall" | RECALL_BY_TIME | RECALL_LATEST | "show" | "brief" | BRIEF_FILTERED
        ) || self.store.next_offset() > min
        {
            return Ok(());
        }
        // Reject malformed reads in the same order as synchronous dispatch,
        // without delaying their error until an unrelated write arrives.
        self.check_workspace(method, params)?;
        let params = force_actor_principal(params.clone(), principal);
        match method {
            "show" => {
                ShowParams::deserialize(&params)?;
            }
            "brief" | BRIEF_FILTERED => {
                BriefParams::deserialize(&params)?.validate_cursor(&self.store)?;
            }
            _ => {
                RecallParams::deserialize(&params)?;
            }
        }
        let mut offsets = self.store.subscribe_offsets();
        let _ =
            tokio::time::timeout(MIN_OFFSET_TIMEOUT, offsets.wait_for(|&head| head > min)).await;
        self.store
            .wait_for_offset(min, Duration::ZERO)
            .context("waiting for min_offset")
    }

    fn check_workspace(&self, method: &str, params: &Value) -> Result<()> {
        if !self.local_workspace
            && matches!(method, "brief" | BRIEF_FILTERED | "show")
            && params
                .get("workspace")
                .is_some_and(|value| !value.is_null())
        {
            return Err(hivemind_engine::Error::Invalid(
                "workspace paths can only be checked by a local Hivemind client".into(),
            )
            .into());
        }
        Ok(())
    }

    /// Shared-service dispatch: when `principal` is set, it overrides any
    /// client-supplied / env TOFU actor principal (token subject wins).
    pub fn dispatch_with_principal(
        &self,
        method: &str,
        params: Value,
        principal: Option<&str>,
    ) -> Result<Value> {
        self.check_workspace(method, &params)?;
        let params = force_actor_principal(params, principal);
        match method {
            "hello" | "ping" => Ok(serde_json::to_value(self.hello())?),
            "remember" | REMEMBER_IF_ABSENT_ABOUT | REMEMBER_WITH_LEASE => {
                self.remember(method, params)
            }
            "recall" | RECALL_BY_TIME | RECALL_LATEST => self.recall(method, params),
            "brief" | BRIEF_FILTERED => self.brief(params),
            "show" => self.show(params),
            "retract" => self.retract(params),
            "forget" => self.forget(params),
            "invalidate" => self.invalidate(params),
            "link" => self.link(params),
            "feedback" => self.feedback(params),
            "promote" => self.promote(params),
            "lease_acquire" => self.lease_acquire(params),
            "lease_renew" => self.lease_renew(params),
            "lease_release" => self.lease_release(params),
            "lease_show" => self.lease_show(params),
            "changes_since" => self.changes_since(params),
            "watch_changes" => self.watch_changes(params),
            "put" => self.put(params),
            "stats" => Ok(serde_json::to_value(self.store.stats())?),
            other => Err(anyhow!("unknown method `{other}`")),
        }
    }

    fn actor_from(&self, params: &ActorParams) -> Actor {
        let principal = params
            .principal
            .clone()
            .or_else(|| std::env::var("HIVEMIND_PRINCIPAL").ok())
            .or_else(|| std::env::var("USER").ok())
            .unwrap_or_else(|| "anonymous".into());
        Actor {
            principal,
            kind: if params.human {
                ActorKind::Human
            } else {
                ActorKind::Agent
            },
            agent: params
                .agent
                .clone()
                .or_else(|| std::env::var("HIVEMIND_AGENT").ok()),
            session: params
                .session
                .clone()
                .or_else(|| std::env::var("HIVEMIND_SESSION").ok()),
        }
    }

    fn mark_session_tainted(&self, actor: &Actor) {
        let key = session_taint_key(&actor.principal, actor.session.as_deref());
        if let Ok(mut guard) = self.session_taint.lock() {
            guard.insert(key);
        }
    }

    fn session_is_tainted(&self, actor: &Actor) -> bool {
        let key = session_taint_key(&actor.principal, actor.session.as_deref());
        self.session_taint
            .lock()
            .map(|g| g.contains(&key))
            .unwrap_or(false)
    }

    fn wait_if_needed(&self, min_offset: Option<u64>) -> Result<()> {
        if let Some(min) = min_offset {
            self.store
                .wait_for_offset(min, MIN_OFFSET_TIMEOUT)
                .context("waiting for min_offset")?;
        }
        Ok(())
    }

    fn remember(&self, method: &str, params: Value) -> Result<Value> {
        let p: RememberParams = serde_json::from_value(params)?;
        if method == REMEMBER_IF_ABSENT_ABOUT && p.if_absent_about.is_none() {
            anyhow::bail!("{REMEMBER_IF_ABSENT_ABOUT} requires an if_absent_about entity");
        }
        let lease = match (p.lease.as_deref(), p.lease_token) {
            (Some(item), Some(token)) => Some((item, token)),
            (None, None) if method != REMEMBER_WITH_LEASE => None,
            _ => anyhow::bail!("remember requires both lease and lease_token for a guarded write"),
        };
        let actor = self.actor_from(&p.actor);
        let now = Timestamp::now();
        let mut data = ClaimData::new(p.kind, p.statement, p.scope);
        data.about = p.about.unwrap_or_default();
        if let Some(when) = p.when {
            data.applies_when = when.into_iter().collect();
        }
        if let Some(fields) = p.fields {
            for (k, v) in fields {
                data.payload.insert(k, Value::String(v));
            }
        }
        data.valid_from = p
            .valid_from
            .as_deref()
            .map(|t| Timestamp::parse_relative(t, now))
            .transpose()?;
        data.review_by = p
            .review_by
            .as_deref()
            .map(|t| Timestamp::parse_relative(t, now))
            .transpose()?;
        if let Some(method) = p.method {
            data.provenance.method = method;
        } else if actor.kind == ActorKind::Human {
            data.provenance.method = Method::Human;
        }
        if let Some(origin) = p.origin {
            data.provenance.origin = origin;
        }
        // Session that consumed untrusted/tainted content cannot launder a
        // "self-authored" write into trusted memory: force external origin so
        // the claim stays tainted across replay (same as Origin::External).
        if self.session_is_tainted(&actor) {
            data.provenance.origin = Origin::External;
        }
        if let Some(hashes) = p.evidence_artifacts {
            for hash in hashes {
                data.provenance.evidence.push(EvidenceRef::Artifact(hash));
            }
        }
        if let Some(urls) = p.evidence_urls {
            for url in urls {
                data.provenance.evidence.push(EvidenceRef::Url(url));
            }
        }
        if let Some(quotes) = p.quotes {
            for quote in quotes {
                data.provenance.evidence.push(EvidenceRef::Quote(quote));
            }
        }
        if let Some(cites) = p.cites {
            data.provenance.citations = cites;
        }
        if let Some(derived_from) = p.derived_from {
            data.provenance.derived_from = resolve_many(&self.store, &derived_from)?;
        }
        let mut req = hivemind_engine::Remember::new(data);
        if let Some(ids) = p.supersedes {
            req.supersedes = resolve_many(&self.store, &ids)?;
        }
        req.idempotency_key = p.idempotency_key;
        let guard = p.if_absent_about.as_deref();
        let receipt = match lease {
            Some((item, token)) => self
                .store
                .remember_with_lease(&actor, req, guard, item, token)?,
            None => self.store.remember_with_guard(&actor, req, guard)?,
        };
        crate::obs::record_remember();
        Ok(serde_json::to_value(receipt)?)
    }

    fn recall(&self, method: &str, params: Value) -> Result<Value> {
        let p: RecallParams = serde_json::from_value(params)?;
        let actor = self.actor_from(&p.actor);
        self.wait_if_needed(p.min_offset)?;
        let query = Query {
            text: p.query,
            scopes: p.scopes.unwrap_or_default(),
            kinds: p.kinds.unwrap_or_default(),
            about: p.about.unwrap_or_default(),
            context: ctx_map(p.ctx.unwrap_or_default()),
            include_history: p.history.unwrap_or(false),
            timeline: p.timeline,
            latest: p.latest || method == RECALL_LATEST,
            recorded: RecordedWindow::parse(
                p.since.as_deref(),
                p.before.as_deref(),
                Timestamp::now(),
            )?,
            include_inapplicable: p.all_contexts.unwrap_or(false),
            limit: p.limit,
            budget_tokens: p.budget,
            entity_boost: true,
            expand_top: p.expand_top.unwrap_or(DEFAULT_EXPAND_TOP),
            ..Query::default()
        };
        let recall = self.store.recall(&query);
        if recall
            .cards
            .iter()
            .any(|c| consumption_taints_session(c.trust, c.tainted))
        {
            self.mark_session_tainted(&actor);
        }
        crate::obs::record_recall();
        Ok(serde_json::to_value(recall)?)
    }

    fn brief(&self, params: Value) -> Result<Value> {
        let p: BriefParams = serde_json::from_value(params)?;
        p.validate_cursor(&self.store)?;
        self.wait_if_needed(p.min_offset)?;
        let req = BriefRequest {
            text: p.query.unwrap_or_default(),
            kinds: p.kinds.unwrap_or_default(),
            scopes: p.scopes.unwrap_or_default(),
            context: ctx_map(p.ctx.unwrap_or_default()),
            workspace: p.workspace,
            limit: p.limit,
            budget_tokens: p.budget,
            min_offset: p.min_offset,
            ..BriefRequest::default()
        };
        let brief = match p.store_id.as_deref().zip(p.since_offset) {
            Some((id, offset)) => self.store.brief_since(&req, id, offset)?,
            None => self.store.brief(&req),
        };
        crate::obs::record_recall();
        Ok(serde_json::to_value(brief)?)
    }

    fn show(&self, params: Value) -> Result<Value> {
        let p: ShowParams = serde_json::from_value(params)?;
        let actor = self.actor_from(&p.actor);
        self.wait_if_needed(p.min_offset)?;
        let id = self.store.resolve(&p.id)?;
        let ctx = p.ctx.map(ctx_map).filter(|c| !c.is_empty());
        let detail = self
            .store
            .get_with_workspace(&id, ctx.as_ref(), p.workspace.as_deref())
            .ok_or_else(|| anyhow!("claim {id} missing after resolve"))?;
        if consumption_taints_session(detail.belief.trust, detail.tainted) {
            self.mark_session_tainted(&actor);
        }
        Ok(serde_json::to_value(detail)?)
    }

    fn put(&self, params: Value) -> Result<Value> {
        let p: PutParams = serde_json::from_value(params)?;
        let actor = self.actor_from(&p.actor);
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(p.data_base64.as_bytes())
            .context("decode base64 artifact payload")?;
        let (hash, receipt) = self.store.put_artifact(
            &actor,
            &bytes,
            p.media_type,
            p.name,
            p.origin.unwrap_or(Origin::ToolOutput),
        )?;
        Ok(json!({ "hash": hash, "receipt": receipt }))
    }

    fn retract(&self, params: Value) -> Result<Value> {
        let p: RetractParams = serde_json::from_value(params)?;
        let actor = self.actor_from(&p.actor);
        let id = self.store.resolve(&p.id)?;
        let corrected_by = p
            .corrected_by
            .as_deref()
            .map(|t| self.store.resolve(t))
            .transpose()?;
        let receipt = self.store.retract(
            &actor,
            id,
            p.reason.unwrap_or(RetractReason::Wrong),
            p.note.as_deref().unwrap_or(""),
            corrected_by,
            p.idempotency_key,
        )?;
        Ok(serde_json::to_value(receipt)?)
    }

    fn forget(&self, params: Value) -> Result<Value> {
        let p: ForgetParams = serde_json::from_value(params)?;
        let actor = self.actor_from(&p.actor);
        let id = self.store.resolve(&p.id)?;
        let receipt = self
            .store
            .forget(&actor, id, &p.reason, p.idempotency_key)?;
        Ok(serde_json::to_value(receipt)?)
    }

    fn invalidate(&self, params: Value) -> Result<Value> {
        let p: InvalidateParams = serde_json::from_value(params)?;
        let actor = self.actor_from(&p.actor);
        let id = self.store.resolve(&p.id)?;
        let at = p.at.as_deref().map(parse_time).transpose()?;
        let receipt = self
            .store
            .invalidate(&actor, id, at, &p.reason, p.idempotency_key)?;
        Ok(serde_json::to_value(receipt)?)
    }

    fn link(&self, params: Value) -> Result<Value> {
        let p: LinkParams = serde_json::from_value(params)?;
        let actor = self.actor_from(&p.actor);
        let from = self.store.resolve(&p.from)?;
        let to = self.store.resolve(&p.to)?;
        let receipt = self.store.link(
            &actor,
            from,
            to,
            p.kind,
            p.note.as_deref(),
            Vec::new(),
            p.idempotency_key,
        )?;
        Ok(serde_json::to_value(receipt)?)
    }

    fn feedback(&self, params: Value) -> Result<Value> {
        let p: FeedbackParams = serde_json::from_value(params)?;
        let actor = self.actor_from(&p.actor);
        let id = self.store.resolve(&p.id)?;
        let receipt = self.store.feedback(
            &actor,
            id,
            p.outcome,
            p.note.as_deref(),
            Vec::new(),
            p.idempotency_key,
        )?;
        Ok(serde_json::to_value(receipt)?)
    }

    fn promote(&self, params: Value) -> Result<Value> {
        let p: PromoteParams = serde_json::from_value(params)?;
        let actor = self.actor_from(&p.actor);
        let id = self.store.resolve(&p.id)?;
        let receipt = self.store.promote(&actor, id, p.scope, p.idempotency_key)?;
        Ok(serde_json::to_value(receipt)?)
    }

    fn lease_acquire(&self, params: Value) -> Result<Value> {
        let p: LeaseAcquireParams = serde_json::from_value(params)?;
        let actor = self.actor_from(&p.actor);
        let receipt = self.store.acquire_lease(
            &actor,
            &p.work_item,
            Duration::from_secs(p.ttl_secs.unwrap_or(3600)),
            p.note.as_deref(),
        )?;
        Ok(serde_json::to_value(receipt)?)
    }

    fn lease_renew(&self, params: Value) -> Result<Value> {
        let p: LeaseRenewParams = serde_json::from_value(params)?;
        let actor = self.actor_from(&p.actor);
        let receipt = self.store.renew_lease(
            &actor,
            &p.work_item,
            p.token,
            Duration::from_secs(p.ttl_secs.unwrap_or(3600)),
        )?;
        Ok(serde_json::to_value(receipt)?)
    }

    fn lease_release(&self, params: Value) -> Result<Value> {
        let p: LeaseReleaseParams = serde_json::from_value(params)?;
        let actor = self.actor_from(&p.actor);
        let receipt = self.store.release_lease(&actor, &p.work_item, p.token)?;
        Ok(serde_json::to_value(receipt)?)
    }

    fn lease_show(&self, params: Value) -> Result<Value> {
        let p: LeaseShowParams = serde_json::from_value(params)?;
        if let Some(id) = p.work_item {
            let lease = self
                .store
                .lease(&id)
                .ok_or_else(|| anyhow!("no lease for `{id}`"))?;
            Ok(serde_json::to_value(lease)?)
        } else {
            Ok(serde_json::to_value(self.store.leases())?)
        }
    }
}

fn ctx_map(pairs: Vec<(String, String)>) -> Context {
    pairs.into_iter().collect()
}

fn resolve_many(store: &Store, ids: &[String]) -> Result<Vec<ClaimId>> {
    ids.iter().map(|id| Ok(store.resolve(id)?)).collect()
}

fn parse_time(text: &str) -> Result<Timestamp> {
    Timestamp::parse_relative(text, Timestamp::now()).map_err(|e| anyhow!("{e}"))
}

#[derive(Debug, Deserialize)]
struct RememberParams {
    statement: String,
    #[serde(default = "default_kind")]
    kind: ClaimKind,
    scope: Scope,
    about: Option<Vec<String>>,
    if_absent_about: Option<String>,
    lease: Option<String>,
    lease_token: Option<u64>,
    when: Option<Vec<(String, String)>>,
    fields: Option<Vec<(String, String)>>,
    supersedes: Option<Vec<String>>,
    /// Content origin; `external` marks the claim untrusted (scenario 10).
    origin: Option<Origin>,
    method: Option<Method>,
    /// Optional artifact hashes (from `put`) cited as evidence.
    evidence_artifacts: Option<Vec<BlobHash>>,
    /// Optional URL evidence pointers (for example issue comments).
    evidence_urls: Option<Vec<String>>,
    /// Optional verbatim evidence quotes.
    quotes: Option<Vec<String>>,
    /// Optional code citations.
    cites: Option<Vec<Citation>>,
    derived_from: Option<Vec<String>>,
    valid_from: Option<String>,
    review_by: Option<String>,
    idempotency_key: Option<String>,
    #[serde(default)]
    actor: ActorParams,
}

fn default_kind() -> ClaimKind {
    ClaimKind::Fact
}

#[derive(Debug, Deserialize)]
struct RecallParams {
    #[serde(default)]
    query: String,
    scopes: Option<Vec<Scope>>,
    kinds: Option<Vec<ClaimKind>>,
    about: Option<Vec<String>>,
    ctx: Option<Vec<(String, String)>>,
    history: Option<bool>,
    #[serde(default)]
    timeline: bool,
    #[serde(default)]
    latest: bool,
    since: Option<String>,
    before: Option<String>,
    all_contexts: Option<bool>,
    limit: Option<usize>,
    budget: Option<usize>,
    expand_top: Option<usize>,
    min_offset: Option<u64>,
    /// Used for session-taint keying when this recall returns untrusted content.
    #[serde(default)]
    actor: ActorParams,
}

#[derive(Debug, Deserialize)]
struct BriefParams {
    query: Option<String>,
    kinds: Option<Vec<ClaimKind>>,
    since_offset: Option<u64>,
    store_id: Option<String>,
    scopes: Option<Vec<Scope>>,
    ctx: Option<Vec<(String, String)>>,
    workspace: Option<PathBuf>,
    limit: Option<usize>,
    budget: Option<usize>,
    min_offset: Option<u64>,
}

impl BriefParams {
    fn validate_cursor(&self, store: &Store) -> Result<()> {
        anyhow::ensure!(
            self.store_id.is_some() == self.since_offset.is_some(),
            "brief requires store_id and since_offset together"
        );
        // A write can advance the head, but it cannot change the store identity.
        // Leave the offset range check to brief_since after the wait.
        if let Some(id) = &self.store_id
            && id != &store.manifest().store_id
        {
            return Err(hivemind_engine::Error::Invalid(
                "brief cursor belongs to a different store".into(),
            )
            .into());
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
struct ShowParams {
    id: String,
    ctx: Option<Vec<(String, String)>>,
    workspace: Option<PathBuf>,
    min_offset: Option<u64>,
    /// Used for session-taint keying when this show returns untrusted content.
    #[serde(default)]
    actor: ActorParams,
}

#[derive(Debug, Deserialize)]
struct PutParams {
    data_base64: String,
    media_type: Option<String>,
    name: Option<String>,
    origin: Option<Origin>,
    #[serde(default)]
    actor: ActorParams,
}

#[derive(Debug, Deserialize)]
struct RetractParams {
    id: String,
    reason: Option<RetractReason>,
    note: Option<String>,
    corrected_by: Option<String>,
    idempotency_key: Option<String>,
    #[serde(default)]
    actor: ActorParams,
}

#[derive(Debug, Deserialize)]
struct ForgetParams {
    id: String,
    reason: String,
    idempotency_key: Option<String>,
    #[serde(default)]
    actor: ActorParams,
}

#[derive(Debug, Deserialize)]
struct InvalidateParams {
    id: String,
    reason: String,
    at: Option<String>,
    idempotency_key: Option<String>,
    #[serde(default)]
    actor: ActorParams,
}

#[derive(Debug, Deserialize)]
struct LinkParams {
    from: String,
    to: String,
    kind: EdgeKind,
    note: Option<String>,
    idempotency_key: Option<String>,
    #[serde(default)]
    actor: ActorParams,
}

#[derive(Debug, Deserialize)]
struct FeedbackParams {
    id: String,
    outcome: Outcome,
    note: Option<String>,
    idempotency_key: Option<String>,
    #[serde(default)]
    actor: ActorParams,
}

#[derive(Debug, Deserialize)]
struct PromoteParams {
    id: String,
    /// Wider target scope (for example `team:acme` from `project:acme/api`).
    scope: Scope,
    idempotency_key: Option<String>,
    #[serde(default)]
    actor: ActorParams,
}

#[derive(Debug, Deserialize)]
struct LeaseAcquireParams {
    work_item: String,
    ttl_secs: Option<u64>,
    note: Option<String>,
    #[serde(default)]
    actor: ActorParams,
}

#[derive(Debug, Deserialize)]
struct LeaseRenewParams {
    work_item: String,
    token: u64,
    ttl_secs: Option<u64>,
    #[serde(default)]
    actor: ActorParams,
}

#[derive(Debug, Deserialize)]
struct LeaseReleaseParams {
    work_item: String,
    token: u64,
    #[serde(default)]
    actor: ActorParams,
}

#[derive(Debug, Deserialize)]
struct LeaseShowParams {
    work_item: Option<String>,
}

/// Overwrite `params.actor.principal` so shared-path clients cannot spoof identity.
fn force_actor_principal(mut params: Value, principal: Option<&str>) -> Value {
    let Some(principal) = principal else {
        return params;
    };
    let actor = params
        .as_object_mut()
        .map(|obj| obj.entry("actor").or_insert_with(|| json!({})));
    if let Some(Value::Object(map)) = actor {
        map.insert("principal".to_owned(), Value::String(principal.to_owned()));
        // Shared credentials identify machine clients, never a verified human.
        // An actor field supplied by the caller must not elevate trust.
        map.insert("human".to_owned(), Value::Bool(false));
    } else if let Some(obj) = params.as_object_mut() {
        obj.insert("actor".to_owned(), json!({ "principal": principal }));
    }
    params
}
