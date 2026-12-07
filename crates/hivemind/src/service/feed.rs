use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, ensure};
use hivemind_core::Actor;
use hivemind_engine::{ChangePage, ChangesFilter, Error, Store};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{ActorParams, ChangesFilterParams, Service, resolve_many};

pub const DEFAULT_WATCH_LIMIT: usize = 100;
pub use hivemind_engine::CHANGE_PAGE_MAX_EVENTS as MAX_WATCH_LIMIT;
pub const MAX_WATCH_WAIT_MS: u64 = 20_000;

#[derive(Deserialize)]
struct FeedParams {
    from: u64,
    limit: Option<usize>,
    filter: Option<ChangesFilterParams>,
    #[serde(default)]
    actor: ActorParams,
}

#[derive(Deserialize)]
struct WatchParams {
    #[serde(flatten)]
    feed: FeedParams,
    store_id: Option<String>,
    wait_ms: Option<u64>,
}

impl ChangesFilterParams {
    fn resolve(self, store: &Store) -> Result<ChangesFilter> {
        Ok(ChangesFilter {
            scopes: self.scopes,
            kinds: self.kinds,
            claims: self
                .claims
                .map(|ids| resolve_many(store, &ids))
                .transpose()?,
        })
    }
}

struct Watch {
    cursor: u64,
    limit: usize,
    filter: Arc<ChangesFilter>,
    deadline: Instant,
    actor: Actor,
}

impl Watch {
    fn new(service: &Service, params: Value) -> Result<Self> {
        let start = Instant::now();
        let WatchParams {
            feed: p,
            wait_ms,
            store_id,
        } = serde_json::from_value(params)?;
        let limit = p.limit.unwrap_or(DEFAULT_WATCH_LIMIT);
        ensure!(
            (1..=MAX_WATCH_LIMIT).contains(&limit),
            "limit must be 1..={MAX_WATCH_LIMIT}"
        );
        let wait_ms = wait_ms.unwrap_or(0);
        ensure!(
            wait_ms <= MAX_WATCH_WAIT_MS,
            "wait_ms must be 0..={MAX_WATCH_WAIT_MS}"
        );
        ensure!(
            store_id
                .as_ref()
                .is_none_or(|id| *id == service.store.manifest().store_id),
            "watch cursor belongs to a different store"
        );
        let head = service.store.next_offset();
        ensure!(
            p.from <= head,
            "watch cursor {} is ahead of the store head {head}",
            p.from
        );
        Ok(Self {
            cursor: p.from,
            limit,
            filter: Arc::new(p.filter.unwrap_or_default().resolve(&service.store)?),
            deadline: start + Duration::from_millis(wait_ms),
            actor: service.actor_from(&p.actor),
        })
    }

    // An empty page with backlog remaining hit a scan budget. Return its cursor
    // immediately so one request cannot monopolize a reader on a selective filter.
    fn wait_after(&mut self, page: &ChangePage) -> Duration {
        self.cursor = page.next_offset;
        if page.events.is_empty() && page.next_offset == page.head_offset {
            self.deadline.saturating_duration_since(Instant::now())
        } else {
            Duration::ZERO
        }
    }
}

impl Service {
    pub(super) fn changes_since(&self, params: Value) -> Result<Value> {
        let p: FeedParams = serde_json::from_value(params)?;
        let filter = p.filter.unwrap_or_default().resolve(&self.store)?;
        let limit = p.limit.unwrap_or(DEFAULT_WATCH_LIMIT);
        let mut page = self.store.changes_since_page(p.from, limit, &filter)?;
        // Preserve historical head-only probes on the polling method.
        if limit == 0 || p.from > page.head_offset {
            page.next_offset = page.head_offset;
        }
        Ok(self.feed_response(&self.actor_from(&p.actor), page, false))
    }

    pub(super) fn watch_changes(&self, params: Value) -> Result<Value> {
        let mut watch = Watch::new(self, params)?;
        loop {
            let page = self
                .store
                .change_page(watch.cursor, watch.limit, &watch.filter)?;
            let wait = watch.wait_after(&page);
            if wait.is_zero() {
                return Ok(self.feed_response(&watch.actor, page, true));
            }
            match self.store.wait_for_offset(watch.cursor, wait) {
                Ok(()) => {}
                Err(Error::Timeout(_)) => return Ok(self.feed_response(&watch.actor, page, true)),
                Err(err) => return Err(err.into()),
            }
        }
    }

    pub(super) async fn watch_changes_async(&self, params: Value) -> Result<Value> {
        // Subscribe before checking the head. A commit racing the read or the
        // wait always updates this receiver, even when no task is currently parked.
        let mut offsets = self.store.subscribe_offsets();
        let mut watch = Watch::new(self, params)?;
        loop {
            let published = *offsets.borrow_and_update();
            let from = watch.cursor;
            let page = if published == from {
                ChangePage {
                    events: Vec::new(),
                    next_offset: from,
                    head_offset: published,
                }
            } else {
                let store = Arc::clone(&self.store);
                let filter = Arc::clone(&watch.filter);
                let limit = watch.limit;
                // A single commit can wake every subscriber. Park excess scans
                // here instead of creating one blocking worker per connection.
                let permit = self.async_feed_reads.clone().acquire_owned().await?;
                tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    store.change_page(from, limit, &filter)
                })
                .await
                .context("reading change feed")??
            };
            if watch.wait_after(&page).is_zero() {
                return Ok(self.feed_response(&watch.actor, page, true));
            }
            let wake = offsets.wait_for(|&head| head > watch.cursor);
            match tokio::time::timeout_at(watch.deadline.into(), wake).await {
                Ok(result) => {
                    result.context("change notification channel closed")?;
                }
                Err(_) => return Ok(self.feed_response(&watch.actor, page, true)),
            }
        }
    }

    fn feed_response(&self, actor: &Actor, page: ChangePage, watch: bool) -> Value {
        if !page.events.is_empty() && self.store.events_taint_session(&page.events) {
            self.mark_session_tainted(actor);
        }
        let mut response = json!({ "next_offset": page.next_offset });
        if watch {
            response["head_offset"] = page.head_offset.into();
            response["store_id"] = self.store.manifest().store_id.clone().into();
        }
        response["events"] = Value::Array(
            page.events
                .into_iter()
                .map(|(offset, event)| json!({ "offset": offset, "event": event }))
                .collect(),
        );
        response
    }
}
