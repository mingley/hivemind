//! In-memory projections of the log: claims, entities, edges, artifacts,
//! idempotency keys, and the lexical index. Each is a pure function of the log,
//! so replaying the log always rebuilds them exactly.
//!
//! Claim projections are a compact **keydir**: filter and rank fields stay in
//! RAM, with a short statement cache for cards. Full [`ClaimData`] is loaded
//! from the log by stored offset on demand (show / detail).
//!
//! Scopes, principals, and entity keys are interned as [`Arc<str>`] so repeated
//! values share one allocation.
//!
//! The belief policy ([`State::belief`]) derives verification and trust from
//! evidence, edges, and feedback at read time. Beliefs are never stored, so a
//! policy change re-scores history consistently.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use hivemind_core::{
    Actor, ActorKind, BELIEF_POLICY, BlobHash, ClaimData, ClaimId, ClaimKind, EdgeKind, Event,
    EventBody, EventId, EvidenceRef, Origin, Outcome, RetractReason, Scope, Status, Timestamp,
    TrustTier, Verification,
};
use serde::Serialize;
use smallvec::SmallVec;

use crate::lexical::{DEFAULT_MAX_TERMS, LexicalIndex};
use crate::vector::VectorIndex;

/// Characters kept in the in-memory statement cache for cards and edge previews.
pub const STATEMENT_CACHE_CHARS: usize = 280;

#[derive(Clone, Debug, Default, Serialize)]
pub struct FeedbackTally {
    pub helpful: u32,
    pub unhelpful: u32,
    pub harmful: u32,
    pub not_applicable: u32,
}

#[derive(Clone, Debug, Serialize)]
pub struct Retraction {
    pub reason: RetractReason,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub note: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub corrected_by: Option<ClaimId>,
    pub recorded_at: Timestamp,
    pub by: Arc<str>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Invalidation {
    /// When the claim stopped being true in the world.
    pub at: Timestamp,
    pub reason: String,
    pub recorded_at: Timestamp,
    pub by: Arc<str>,
}

/// Tombstone left after privacy erasure (`forget`).
#[derive(Clone, Debug, Serialize)]
pub struct Forgetting {
    pub reason: String,
    pub recorded_at: Timestamp,
    pub by: Arc<str>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub purged_blobs: Vec<BlobHash>,
}

/// One line of support: a principal and the evidence they offered. Lines that
/// share a principal or any evidence collapse into one independent group.
#[derive(Clone, Debug)]
struct Support {
    principal: Arc<str>,
    evidence: BTreeSet<Arc<str>>,
}

/// Compact claim projection (keydir). Full claim bodies live in the log at
/// [`ClaimRow::offset`] and are loaded on demand for show/detail.
#[derive(Clone, Debug)]
pub struct ClaimRow {
    pub doc: u32,
    pub id: ClaimId,
    pub kind: ClaimKind,
    pub scope: Scope,
    pub about: Vec<Arc<str>>,
    pub applies_when: Arc<BTreeMap<String, String>>,
    pub review_by: Option<Timestamp>,
    /// Short statement for recall cards; may be truncated.
    pub statement_cache: String,
    pub statement_truncated: bool,
    pub evidence_count: usize,
    pub citations_count: usize,
    pub derived_from: Vec<ClaimId>,
    /// Provenance evidence keys, used when crediting support edges and erasure.
    pub(crate) evidence_keys: BTreeSet<Arc<str>>,
    pub author_principal: Arc<str>,
    pub author_kind: ActorKind,
    pub author_agent: Option<Arc<str>>,
    pub author_session: Option<Arc<str>>,
    pub event: EventId,
    /// Log offset of the `ClaimAsserted` event; used to reload full [`ClaimData`].
    pub offset: u64,
    pub recorded_at: Timestamp,
    pub status: Status,
    pub supersedes: Vec<ClaimId>,
    pub superseded_by: Option<ClaimId>,
    pub superseded_at: Option<Timestamp>,
    pub retraction: Option<Box<Retraction>>,
    pub invalidation: Option<Box<Invalidation>>,
    pub forgetting: Option<Box<Forgetting>>,
    /// Derived from external content, directly or through `derived_from`.
    pub tainted: bool,
    pub feedback: FeedbackTally,
    /// Last validated use: helpful feedback with evidence, or a human confirmation.
    pub last_validated_at: Option<Timestamp>,
    /// The author was a human. Never inferred from writer-chosen labels.
    pub authored_by_human: bool,
    /// A human confirmed the claim through helpful feedback.
    pub reviewed_by_human: bool,
    supports: Vec<Support>,
}

impl ClaimRow {
    pub fn author(&self) -> Actor {
        Actor {
            principal: self.author_principal.to_string(),
            kind: self.author_kind,
            agent: self.author_agent.as_ref().map(|a| a.to_string()),
            session: self.author_session.as_ref().map(|a| a.to_string()),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct EdgeRow {
    pub from: ClaimId,
    pub to: ClaimId,
    pub kind: EdgeKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<EvidenceRef>,
    pub by: Arc<str>,
    pub recorded_at: Timestamp,
    pub offset: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct ArtifactRow {
    pub hash: BlobHash,
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub origin: Origin,
    pub recorded_at: Timestamp,
    pub by: Arc<str>,
}

/// Exclusive hold on a work item, with a fencing token.
#[derive(Clone, Debug, Serialize)]
pub struct LeaseRow {
    pub work_item: String,
    /// Monotonic fencing token; stale writers are rejected.
    pub token: u64,
    pub holder: Arc<str>,
    pub holder_kind: ActorKind,
    pub acquired_at: Timestamp,
    pub expires_at: Timestamp,
    pub released: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl LeaseRow {
    pub fn is_active(&self, now: Timestamp) -> bool {
        !self.released && self.expires_at >= now
    }
}

/// The original result of an idempotent write.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Ack {
    pub event: EventId,
    pub offset: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claim: Option<ClaimId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Belief {
    pub policy: &'static str,
    pub verification: Verification,
    pub trust: TrustTier,
    /// Independent evidence groups supporting the claim.
    pub independent_support: usize,
    /// Active claims that contradict this one.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<ClaimId>,
}

/// Shared string table for scopes, principals, and entity keys.
#[derive(Debug, Default)]
pub struct Interner {
    table: HashMap<Arc<str>, ()>,
}

impl Interner {
    pub fn intern(&mut self, s: &str) -> Arc<str> {
        if let Some((existing, _)) = self.table.get_key_value(s) {
            return Arc::clone(existing);
        }
        let arc: Arc<str> = Arc::from(s);
        self.table.insert(Arc::clone(&arc), ());
        arc
    }

    pub fn len(&self) -> usize {
        self.table.len()
    }

    pub fn is_empty(&self) -> bool {
        self.table.is_empty()
    }
}

#[derive(Debug, Default)]
struct ScopeClaims {
    // Includes historical claims; forgetting removes a posting.
    docs: SmallVec<[u32; 1]>,
    active: usize,
}

#[derive(Debug)]
pub struct State {
    condition_sets: HashMap<BTreeMap<String, String>, Arc<BTreeMap<String, String>>>,
    pub(crate) claims: Vec<ClaimRow>,
    // Wall time can move backwards, including in imported or recovered logs.
    recorded_in_order: bool,
    // UUID byte order is also hexadecimal prefix order. One index serves both
    // full IDs and prefix ranges regardless of claim insertion order.
    by_id: BTreeMap<ClaimId, u32>,
    by_scope: HashMap<Scope, ScopeClaims>,
    active: usize,
    // Original erasure event and offset by document. Only forgotten claims
    // need this data. Document order also preserves the order of startup cleanup.
    pub(crate) tombstones: BTreeMap<u32, (EventId, u64)>,
    pub(crate) by_entity: HashMap<Arc<str>, SmallVec<[u32; 1]>>,
    pub(crate) edges: Vec<EdgeRow>,
    edges_by_claim: HashMap<ClaimId, Vec<u32>>,
    pub(crate) artifacts: HashMap<BlobHash, ArtifactRow>,
    pub(crate) leases: HashMap<String, LeaseRow>,
    idempotency: HashMap<(Arc<str>, String), Ack>,
    pub(crate) lexical: LexicalIndex,
    pub(crate) vectors: VectorIndex,
    pub(crate) intern: Interner,
    pub(crate) next_offset: u64,
    /// `(offset, truncated bytes)` of every recorded recovery.
    pub(crate) recoveries: Vec<(u64, u64)>,
    /// Events that referenced unknown records during replay. Writes are
    /// validated before they reach the log, so this stays zero unless the log
    /// was edited by hand.
    pub(crate) skipped: u64,
}

impl Default for State {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_TERMS)
    }
}

/// Retrieve each requested posting list once, including when a caller repeats a filter.
fn posting_lists<'a, K: Ord>(
    keys: &[K],
    lookup: impl Fn(&K) -> Option<&'a [u32]>,
) -> SmallVec<[&'a [u32]; 4]> {
    let mut keys: SmallVec<[&K; 4]> = keys.iter().collect();
    keys.sort_unstable();
    keys.dedup();
    keys.into_iter().filter_map(lookup).collect()
}

impl State {
    pub fn new(max_terms: usize) -> Self {
        Self {
            condition_sets: HashMap::new(),
            claims: Vec::new(),
            recorded_in_order: true,
            by_id: BTreeMap::new(),
            by_scope: HashMap::new(),
            active: 0,
            tombstones: BTreeMap::new(),
            by_entity: HashMap::new(),
            edges: Vec::new(),
            edges_by_claim: HashMap::new(),
            artifacts: HashMap::new(),
            leases: HashMap::new(),
            idempotency: HashMap::new(),
            lexical: LexicalIndex::with_max_terms(max_terms),
            vectors: VectorIndex::default(),
            intern: Interner::default(),
            next_offset: 0,
            recoveries: Vec::new(),
            skipped: 0,
        }
    }

    pub fn row(&self, id: &ClaimId) -> Option<&ClaimRow> {
        self.by_id.get(id).map(|doc| &self.claims[*doc as usize])
    }

    pub(crate) fn ids_with_prefix(
        &self,
        prefix: u128,
        suffix_bits: usize,
    ) -> impl Iterator<Item = ClaimId> {
        let first = prefix << suffix_bits;
        let last = first | ((1u128 << suffix_bits) - 1);
        let id = |bits| ClaimId::from_uuid(uuid::Uuid::from_u128(bits));
        self.by_id.range(id(first)..=id(last)).map(|(id, _)| *id)
    }

    fn row_mut(&mut self, id: &ClaimId) -> Option<&mut ClaimRow> {
        self.by_id
            .get(id)
            .copied()
            .map(|doc| &mut self.claims[doc as usize])
    }

    // Keep status and the counts used by ordered reads in sync during replay.
    fn deactivate(&mut self, id: &ClaimId, status: Status) -> Option<&mut ClaimRow> {
        debug_assert_ne!(status, Status::Active);
        let doc = *self.by_id.get(id)?;
        let row = &mut self.claims[doc as usize];
        // Only the first replacement wins. An old claim may still be
        // retracted or forgotten without another change to the active count.
        if status == Status::Superseded && row.status != Status::Active {
            return None;
        }
        if row.status == Status::Active {
            self.active -= 1;
            self.by_scope
                .get_mut(&row.scope)
                .expect("active scope")
                .active -= 1;
        }
        if row.status != Status::Forgotten {
            row.status = status;
        }
        Some(row)
    }

    /// Return a current claim for an exact entity in one scope. Search from recent
    /// IDs first so a long supersession history is cheap to check.
    pub(crate) fn active_about_in_scope(&self, entity: &str, scope: &Scope) -> Option<ClaimId> {
        let entities = self.by_entity.get(entity)?;
        let scopes = &self.by_scope.get(scope)?.docs;
        let (short, long) = if entities.len() <= scopes.len() {
            (entities, scopes)
        } else {
            (scopes, entities)
        };
        short.iter().rev().find_map(|doc| {
            let row = &self.claims[*doc as usize];
            (row.status == Status::Active && long.binary_search(doc).is_ok()).then_some(row.id)
        })
    }

    pub fn claims(&self) -> &[ClaimRow] {
        &self.claims
    }

    pub(crate) fn chronological_claims(&self) -> Option<&[ClaimRow]> {
        self.recorded_in_order.then_some(&self.claims)
    }

    pub(crate) fn scope_postings(&self, scopes: &[Scope]) -> SmallVec<[&[u32]; 4]> {
        posting_lists(scopes, |scope| {
            self.by_scope.get(scope).map(|s| s.docs.as_slice())
        })
    }

    /// Number of rows eligible by status, before further query filters.
    pub(crate) fn visible_count(&self, scope: Option<&Scope>, history: bool) -> usize {
        if let Some(scope) = scope {
            return self
                .by_scope
                .get(scope)
                .map_or(0, |s| if history { s.docs.len() } else { s.active });
        }
        if history {
            self.claims.len() - self.tombstones.len()
        } else {
            self.active
        }
    }

    pub(crate) fn search_candidates(
        &self,
        text: &str,
        scopes: &[Scope],
        about: &[String],
        include_history: bool,
    ) -> Vec<(u32, f32)> {
        let search = |lists: &[&[u32]]| {
            if text.trim().is_empty() {
                if lists.is_empty() {
                    return (0..self.claims.len() as u32)
                        .map(|doc| (doc, 1.0))
                        .collect();
                }
                return lists
                    .iter()
                    .flat_map(|docs| docs.iter().map(|&doc| (doc, 1.0)))
                    .collect();
            }
            self.lexical.search_in_docs(text, lists, |doc| {
                let status = self.claims[doc as usize].status;
                status != Status::Forgotten && (include_history || status == Status::Active)
            })
        };

        let scope_lists = self.scope_postings(scopes);
        if !scopes.is_empty() && scope_lists.is_empty() {
            return Vec::new();
        }
        if about.is_empty() {
            return search(&scope_lists);
        }
        let entities = posting_lists(about, |key| {
            self.by_entity.get(key.as_str()).map(SmallVec::as_slice)
        });
        if entities.is_empty() {
            return Vec::new();
        }

        // Rank from the smaller filter. Recall checks both filters on every
        // survivor. Scope lists are disjoint; entity lists can overlap.
        let scope_count = if scopes.is_empty() {
            self.claims.len()
        } else {
            scope_lists.iter().map(|docs| docs.len()).sum()
        };
        if entities.iter().map(|docs| docs.len()).sum::<usize>() >= scope_count {
            return search(&scope_lists);
        }
        if entities.len() == 1 {
            return search(&entities);
        }
        let mut docs: Vec<u32> = entities.into_iter().flatten().copied().collect();
        docs.sort_unstable();
        docs.dedup();
        search(&[&docs])
    }

    /// Purge projection content for a forgotten claim. Keeps the id/tombstone
    /// so audit and reopen stay consistent; removes searchable payload.
    fn shred_claim(
        &mut self,
        claim: &ClaimId,
        doc: u32,
        reason: &str,
        at: Timestamp,
        by: &Arc<str>,
        purged_blobs: &[BlobHash],
    ) {
        self.lexical.clear_doc(doc);
        self.vectors.remove(doc);
        let scope = &self.claims[doc as usize].scope;
        if let Some(postings) = self.by_scope.get_mut(scope) {
            let docs = &mut postings.docs;
            if let Ok(index) = docs.binary_search(&doc) {
                docs.remove(index);
            }
            if docs.is_empty() {
                self.by_scope.remove(scope);
            }
        }

        // Drop entity postings so forgotten claims cannot be found by entity.
        for entity in std::mem::take(&mut self.claims[doc as usize].about) {
            if let Some(list) = self.by_entity.get_mut(&entity) {
                if let Ok(index) = list.binary_search(&doc) {
                    list.remove(index);
                }
                if list.is_empty() {
                    self.by_entity.remove(&entity);
                }
            }
        }

        // Scrub edge payloads that may quote forgotten content.
        if let Some(indexes) = self.edges_by_claim.get(claim).cloned() {
            for idx in indexes {
                if let Some(edge) = self.edges.get_mut(idx as usize) {
                    edge.note = None;
                    edge.evidence.clear();
                }
            }
        }

        for hash in purged_blobs {
            self.artifacts.remove(hash);
        }

        if let Some(row) = self.row_mut(claim) {
            row.statement_cache.clear();
            row.statement_truncated = false;
            row.applies_when = Arc::default();
            row.evidence_count = 0;
            row.citations_count = 0;
            row.derived_from.clear();
            row.evidence_keys.clear();
            row.supports.clear();
            row.feedback = FeedbackTally::default();
            row.retraction = None;
            row.invalidation = None;
            row.last_validated_at = None;
            row.tainted = false;
            row.forgetting = Some(Box::new(Forgetting {
                reason: reason.to_owned(),
                recorded_at: at,
                by: Arc::clone(by),
                purged_blobs: purged_blobs.to_vec(),
            }));
        }
    }

    pub fn ack(&self, principal: &str, key: &str) -> Option<Ack> {
        let p = self.lookup_interned(principal)?;
        self.idempotency.get(&(p, key.to_owned())).copied()
    }

    fn lookup_interned(&self, s: &str) -> Option<Arc<str>> {
        self.intern
            .table
            .get_key_value(s)
            .map(|(k, _)| Arc::clone(k))
    }

    /// Edges touching `id`, in either direction.
    pub fn edges_of(&self, id: &ClaimId) -> impl Iterator<Item = &EdgeRow> {
        self.edges_by_claim
            .get(id)
            .into_iter()
            .flatten()
            .map(|i| &self.edges[*i as usize])
    }

    fn intern_scope(&mut self, scope: &Scope) -> Scope {
        match scope.name() {
            None => Scope::Global,
            Some(name) => scope.clone().with_name(self.intern.intern(name)),
        }
    }

    /// Applies one event. Never fails: writes are validated before they reach
    /// the log, and a reference to an unknown record (possible only if the log
    /// was edited by hand) is counted in `skipped` instead of stopping replay.
    pub(crate) fn apply(&mut self, offset: u64, event: &Event) {
        let at = event.recorded_at;
        let by = self.intern.intern(&event.actor.principal);
        let mut known = true;
        match &event.body {
            EventBody::ClaimAsserted {
                claim,
                supersedes,
                data,
            } => {
                if self.by_id.contains_key(claim) {
                    known = false;
                } else {
                    self.insert_claim(offset, event, *claim, supersedes, data);
                    for old in supersedes {
                        if let Some(row) = self.deactivate(old, Status::Superseded) {
                            row.superseded_by = Some(*claim);
                            row.superseded_at = Some(at);
                        }
                    }
                }
            }
            EventBody::ClaimInvalidated {
                claim,
                at: when,
                reason,
            } => match self.deactivate(claim, Status::Invalidated) {
                Some(row) if row.status != Status::Forgotten => {
                    row.invalidation = Some(Box::new(Invalidation {
                        at: *when,
                        reason: reason.clone(),
                        recorded_at: at,
                        by: Arc::clone(&by),
                    }));
                }
                Some(_) => {}
                None => known = false,
            },
            EventBody::ClaimRetracted {
                claim,
                reason,
                note,
                corrected_by,
            } => match self.deactivate(claim, Status::Retracted) {
                Some(row) if row.status != Status::Forgotten => {
                    row.retraction = Some(Box::new(Retraction {
                        reason: *reason,
                        note: note.clone(),
                        corrected_by: *corrected_by,
                        recorded_at: at,
                        by: Arc::clone(&by),
                    }));
                }
                // Older writers could retract forgotten IDs. Erasure stays final.
                Some(_) => {}
                None => known = false,
            },
            EventBody::EdgeAdded {
                from,
                to,
                kind,
                note,
                evidence,
            } => {
                if self.row(from).is_some() && self.row(to).is_some() {
                    self.insert_edge(offset, event, *from, *to, *kind, note, evidence);
                } else {
                    known = false;
                }
            }
            EventBody::FeedbackRecorded {
                claim,
                outcome,
                evidence,
                ..
            } => {
                if self.row(claim).is_none() {
                    known = false;
                } else {
                    match outcome {
                        Outcome::Helpful => {
                            let keys: BTreeSet<Arc<str>> = evidence
                                .iter()
                                .map(|e| self.intern.intern(&e.key()))
                                .collect();
                            let principal = Arc::clone(&by);
                            let is_human = event.actor.kind == ActorKind::Human;
                            let row = self.row_mut(claim).expect("checked above");
                            row.feedback.helpful += 1;
                            if !keys.is_empty() {
                                row.last_validated_at = Some(at);
                                row.supports.push(Support {
                                    principal,
                                    evidence: keys,
                                });
                            }
                            if is_human {
                                row.reviewed_by_human = true;
                                row.last_validated_at = Some(at);
                            }
                        }
                        Outcome::Unhelpful => {
                            self.row_mut(claim)
                                .expect("checked above")
                                .feedback
                                .unhelpful += 1;
                        }
                        Outcome::Harmful => {
                            self.row_mut(claim).expect("checked above").feedback.harmful += 1;
                        }
                        Outcome::NotApplicable => {
                            self.row_mut(claim)
                                .expect("checked above")
                                .feedback
                                .not_applicable += 1;
                        }
                    }
                }
            }
            EventBody::Recovered { truncated_bytes } => {
                self.recoveries.push((offset, *truncated_bytes));
            }
            EventBody::ArtifactStored {
                hash,
                size,
                media_type,
                name,
                origin,
            } => {
                self.artifacts.entry(*hash).or_insert_with(|| ArtifactRow {
                    hash: *hash,
                    size: *size,
                    media_type: media_type.clone(),
                    name: name.clone(),
                    origin: *origin,
                    recorded_at: at,
                    by: Arc::clone(&by),
                });
            }
            EventBody::LeaseAcquired {
                work_item,
                token,
                expires_at,
                note,
            } => {
                self.leases.insert(
                    work_item.clone(),
                    LeaseRow {
                        work_item: work_item.clone(),
                        token: *token,
                        holder: Arc::clone(&by),
                        holder_kind: event.actor.kind,
                        acquired_at: at,
                        expires_at: *expires_at,
                        released: false,
                        note: note.clone(),
                    },
                );
            }
            EventBody::LeaseRenewed {
                work_item,
                token,
                expires_at,
            } => match self.leases.get_mut(work_item) {
                Some(lease) if lease.token == *token && !lease.released => {
                    lease.expires_at = *expires_at;
                }
                _ => known = false,
            },
            EventBody::LeaseReleased { work_item, token } => match self.leases.get_mut(work_item) {
                Some(lease) if lease.token == *token && !lease.released => {
                    lease.released = true;
                }
                _ => known = false,
            },
            EventBody::ClaimForgotten {
                claim,
                reason,
                purged_blobs,
            } => match self.deactivate(claim, Status::Forgotten) {
                Some(row) => {
                    let doc = row.doc;
                    self.tombstones.entry(doc).or_insert((event.id, offset));
                    self.shred_claim(claim, doc, reason, at, &by, purged_blobs);
                }
                None => known = false,
            },
        }
        if !known {
            self.skipped += 1;
        }
        if let Some(key) = &event.idempotency_key {
            let claim = match &event.body {
                EventBody::ClaimAsserted { claim, .. } => Some(*claim),
                other => other.claim(),
            };
            self.idempotency.insert(
                (by, key.clone()),
                Ack {
                    event: event.id,
                    offset,
                    claim,
                },
            );
        }
        self.next_offset = offset + 1;
    }

    fn intern_conditions(
        &mut self,
        conditions: &BTreeMap<String, String>,
    ) -> Arc<BTreeMap<String, String>> {
        if let Some(shared) = self.condition_sets.get(conditions) {
            return shared.clone();
        }
        let shared = Arc::new(conditions.clone());
        // Reuse common contexts without retaining a second copy of arbitrarily
        // many unique maps supplied by writers.
        if self.condition_sets.len() < 1024 {
            self.condition_sets
                .insert(conditions.clone(), shared.clone());
        }
        shared
    }

    fn insert_claim(
        &mut self,
        offset: u64,
        event: &Event,
        id: ClaimId,
        supersedes: &[ClaimId],
        data: &ClaimData,
    ) {
        let doc = self.claims.len() as u32;
        let provenance = &data.provenance;
        let tainted = provenance.origin == Origin::External
            || provenance
                .derived_from
                .iter()
                .any(|input| self.row(input).is_some_and(|r| r.tainted));
        let principal = self.intern.intern(&event.actor.principal);
        let evidence_keys: BTreeSet<Arc<str>> = provenance
            .evidence_keys()
            .into_iter()
            .map(|k| self.intern.intern(&k))
            .collect();
        let mut supports = Vec::new();
        if provenance.has_evidence() {
            supports.push(Support {
                principal: Arc::clone(&principal),
                evidence: evidence_keys.clone(),
            });
        }
        // `provenance.method` is a label the writer chooses, so it never grants trust.
        let authored_by_human = event.actor.kind == ActorKind::Human;
        let mut index_text = data.index_text();
        index_text.push_str(&crate::keys::expand(&data.statement, &data.about));
        self.lexical.add(doc, &index_text);
        let about: Vec<Arc<str>> = data
            .about
            .iter()
            .map(|entity| self.intern.intern(entity))
            .collect();
        for entity in &about {
            let docs = self.by_entity.entry(Arc::clone(entity)).or_default();
            if docs.last() != Some(&doc) {
                docs.push(doc);
            }
        }
        let scope = self.intern_scope(&data.scope);
        let postings = self.by_scope.entry(scope.clone()).or_default();
        postings.docs.push(doc);
        postings.active += 1;
        self.active += 1;
        let (statement_cache, statement_truncated) =
            truncate_statement(&data.statement, STATEMENT_CACHE_CHARS);
        let author_agent = event.actor.agent.as_deref().map(|a| self.intern.intern(a));
        let author_session = event
            .actor
            .session
            .as_deref()
            .map(|s| self.intern.intern(s));
        self.by_id.insert(id, doc);
        let applies_when = self.intern_conditions(&data.applies_when);
        self.recorded_in_order &= self
            .claims
            .last()
            .is_none_or(|last| last.recorded_at <= event.recorded_at);
        self.claims.push(ClaimRow {
            doc,
            id,
            kind: data.kind,
            scope,
            about,
            applies_when,
            review_by: data.review_by,
            statement_cache,
            statement_truncated,
            evidence_count: provenance.evidence.len(),
            citations_count: provenance.citations.len(),
            derived_from: provenance.derived_from.clone(),
            evidence_keys,
            author_principal: principal,
            author_kind: event.actor.kind,
            author_agent,
            author_session,
            event: event.id,
            offset,
            recorded_at: event.recorded_at,
            status: Status::Active,
            supersedes: supersedes.to_vec(),
            superseded_by: None,
            superseded_at: None,
            retraction: None,
            invalidation: None,
            forgetting: None,
            tainted,
            feedback: FeedbackTally::default(),
            last_validated_at: (authored_by_human && !tainted).then_some(event.recorded_at),
            authored_by_human,
            reviewed_by_human: false,
            supports,
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_edge(
        &mut self,
        offset: u64,
        event: &Event,
        from: ClaimId,
        to: ClaimId,
        kind: EdgeKind,
        note: &Option<String>,
        evidence: &[EvidenceRef],
    ) {
        let index = self.edges.len() as u32;
        let by = self.intern.intern(&event.actor.principal);
        self.edges.push(EdgeRow {
            from,
            to,
            kind,
            note: note.clone(),
            evidence: evidence.to_vec(),
            by: Arc::clone(&by),
            recorded_at: event.recorded_at,
            offset,
        });
        self.edges_by_claim.entry(from).or_default().push(index);
        if from != to {
            self.edges_by_claim.entry(to).or_default().push(index);
        }
        if kind == EdgeKind::Supports {
            // Support is credited to whoever adds the edge. The source claim's
            // evidence counts only when that same principal wrote it, so nobody
            // can borrow someone else's evidence to corroborate their own claim.
            let (same_author, source_keys) = {
                let source = self.row(&from).expect("checked by caller");
                (
                    source.author_principal.as_ref() == by.as_ref(),
                    source.evidence_keys.clone(),
                )
            };
            let mut keys: BTreeSet<Arc<str>> = evidence
                .iter()
                .map(|e| self.intern.intern(&e.key()))
                .collect();
            if same_author {
                keys.extend(source_keys);
            }
            if !keys.is_empty() {
                let target = self.row_mut(&to).expect("checked by caller");
                target.supports.push(Support {
                    principal: by,
                    evidence: keys,
                });
            }
        }
    }

    /// Derives verification and trust under [`BELIEF_POLICY`] (`belief-v1`):
    ///
    /// - **Human review:** a human authored the claim (and it isn't derived
    ///   from external content), or a human confirmed it through helpful
    ///   feedback. That makes it `verified` with `human` trust.
    /// - **Disputed:** otherwise, an active claim contradicts it.
    /// - **Corroborated:** two or more independent evidence groups.
    /// - **Taint:** claims derived from external content are `untrusted` until
    ///   another principal corroborates them, or a human reviews them.
    /// - **Derived minimum:** without human review, a derived claim is never
    ///   trusted more than its least trusted input.
    pub fn belief(&self, row: &ClaimRow) -> Belief {
        self.belief_at(row, 0)
    }

    pub(crate) fn read_taints_session(&self, row: &ClaimRow) -> bool {
        // Underived clean claims always have at least Agent trust. A derived
        // claim can inherit Untrusted even when its own taint bit is clear.
        row.tainted
            || (!row.derived_from.is_empty() && self.belief(row).trust == TrustTier::Untrusted)
    }

    fn belief_at(&self, row: &ClaimRow, depth: usize) -> Belief {
        let conflicts: BTreeSet<ClaimId> = self
            .edges_of(&row.id)
            .filter(|edge| edge.kind == EdgeKind::Contradicts)
            .map(|edge| {
                if edge.from == row.id {
                    edge.to
                } else {
                    edge.from
                }
            })
            .filter(|other| {
                *other != row.id && self.row(other).is_some_and(|o| o.status == Status::Active)
            })
            .collect();
        let independent = independent_groups(&row.supports);
        let human_review = row.reviewed_by_human || (row.authored_by_human && !row.tainted);
        let verification = if human_review {
            Verification::Verified
        } else if !conflicts.is_empty() {
            Verification::Disputed
        } else if independent >= 2 {
            Verification::Corroborated
        } else {
            Verification::Unverified
        };
        let mut trust = if human_review {
            TrustTier::Human
        } else if row.tainted {
            if independent >= 2 {
                TrustTier::Agent
            } else {
                TrustTier::Untrusted
            }
        } else if independent >= 2 {
            TrustTier::Corroborated
        } else {
            TrustTier::Agent
        };
        if !human_review {
            for input in &row.derived_from {
                let input_trust = match self.row(input) {
                    Some(r) if depth < MAX_DERIVATION_DEPTH => self.belief_at(r, depth + 1).trust,
                    _ => TrustTier::Untrusted,
                };
                trust = trust.min(input_trust);
            }
        }
        Belief {
            policy: BELIEF_POLICY,
            verification,
            trust,
            independent_support: independent,
            conflicts: conflicts.into_iter().collect(),
        }
    }
}

fn truncate_statement(text: &str, max_chars: usize) -> (String, bool) {
    if text.chars().count() <= max_chars {
        return (text.to_owned(), false);
    }
    let mut cut: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    cut.push('…');
    (cut, true)
}

/// Derivation chains deeper than this are treated as untrusted rather than
/// walked further.
const MAX_DERIVATION_DEPTH: usize = 8;

/// Counts groups of supports that share neither a principal nor any evidence.
/// Ten agents restating one log line are one group.
fn independent_groups(supports: &[Support]) -> usize {
    let mut parent: Vec<usize> = (0..supports.len()).collect();
    fn root(parent: &mut [usize], mut i: usize) -> usize {
        while parent[i] != i {
            parent[i] = parent[parent[i]];
            i = parent[i];
        }
        i
    }
    for i in 0..supports.len() {
        for j in i + 1..supports.len() {
            let related = supports[i].principal == supports[j].principal
                || !supports[i].evidence.is_disjoint(&supports[j].evidence);
            if related {
                let (a, b) = (root(&mut parent, i), root(&mut parent, j));
                parent[a] = b;
            }
        }
    }
    (0..supports.len())
        .filter(|i| root(&mut parent, *i) == *i)
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn support(principal: &str, evidence: &[&str]) -> Support {
        Support {
            principal: Arc::from(principal),
            evidence: evidence.iter().map(|e| Arc::from(*e)).collect(),
        }
    }

    #[test]
    fn repetition_is_not_corroboration() {
        assert_eq!(independent_groups(&[]), 0);
        assert_eq!(
            independent_groups(&[support("a", &["log1"]), support("a", &["log2"])]),
            1
        );
        assert_eq!(
            independent_groups(&[support("a", &["log1"]), support("b", &["log1"])]),
            1,
            "shared evidence is one group"
        );
        assert_eq!(
            independent_groups(&[
                support("a", &["log1"]),
                support("b", &["log2"]),
                support("c", &["log2", "log3"]),
            ]),
            2
        );
    }

    #[test]
    fn interner_deduplicates_equal_strings() {
        let mut intern = Interner::default();
        let a = intern.intern("project:acme/api");
        let b = intern.intern("project:acme/api");
        assert!(Arc::ptr_eq(&a, &b));
        assert_eq!(intern.len(), 1);
        let _ = intern.intern("other");
        assert_eq!(intern.len(), 2);
    }

    #[test]
    fn legacy_retraction_cannot_reopen_a_forgotten_claim() {
        let mut state = State::default();
        let claim = ClaimId::generate();
        let scope = Scope::Project("old-project".into());
        let actor = Actor::agent("writer");
        let mut apply = |body| {
            state.apply(
                state.next_offset,
                &Event {
                    v: hivemind_core::EVENT_VERSION,
                    id: EventId::generate(),
                    recorded_at: Timestamp::now(),
                    actor: actor.clone(),
                    idempotency_key: None,
                    body,
                },
            );
        };
        apply(EventBody::ClaimAsserted {
            claim,
            supersedes: Vec::new(),
            data: Box::new(ClaimData::new(
                ClaimKind::Fact,
                "obsolete claim",
                scope.clone(),
            )),
        });
        apply(EventBody::ClaimForgotten {
            claim,
            reason: "erase".into(),
            purged_blobs: Vec::new(),
        });
        apply(EventBody::ClaimRetracted {
            claim,
            reason: RetractReason::Wrong,
            note: "legacy event after erasure".into(),
            corrected_by: None,
        });
        assert_eq!(state.row(&claim).unwrap().status, Status::Forgotten);
        assert!(!state.by_scope.contains_key(&scope));
        assert_eq!(state.visible_count(None, true), 0);
        assert_eq!(state.visible_count(None, false), 0);
    }

    #[test]
    fn statement_cache_truncates_long_text() {
        let long = "x".repeat(STATEMENT_CACHE_CHARS + 10);
        let (cache, truncated) = truncate_statement(&long, STATEMENT_CACHE_CHARS);
        assert!(truncated);
        assert_eq!(cache.chars().count(), STATEMENT_CACHE_CHARS);
        assert!(cache.ends_with('…'));
    }
}
