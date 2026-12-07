//! hivemind's storage engine.
//!
//! - **Log** ([`log`]): an append-only, checksummed, segmented log. It is the
//!   source of truth; each append is one record, flushed before it is
//!   acknowledged.
//! - **Blobs** ([`blob`]): content-addressed artifacts, durable before they
//!   are referenced.
//! - **Projections** ([`state`]): claims, entities, edges, artifacts, and a
//!   code-aware BM25 index ([`lexical`]), rebuilt from the log on open.
//! - **Retrieval** ([`recall`]): filters, ranking, and compact cards fitted to
//!   a token budget.
//! - **[`Store`]**: the single-owner API tying these together.
//!
//! Design and durability contract: `docs/04-architecture-and-decisions.md`.

pub mod blob;
pub mod codec;
pub mod error;
mod fsutil;
pub mod indexseg;
pub mod keys;
pub mod lexical;
pub mod log;
pub mod recall;
pub mod snapshot;
pub mod state;
pub mod store;
pub mod vector;

pub use codec::{EventCodec, JSON_V1, POSTCARD_V1, encode, encode_with, peek_codec};
pub use error::{Error, Result};
pub use indexseg::LexicalSegment;
pub use log::{
    Durability, FrameError, MAX_RECORD_LEN, Recovery, SEGMENT_FORMAT, SEGMENT_MAGIC, encode_record,
    encode_segment_header, try_decode_record,
};
pub use recall::{
    Brief, BriefRequest, Card, ClaimDetail, DEFAULT_BRIEF_BUDGET_TOKENS, DEFAULT_BRIEF_LIMIT,
    DEFAULT_EXPAND_TOP, Flag, Query, Recall, RecordedWindow, render_brief, render_card,
};
pub use snapshot::SnapshotInfo;
pub use state::{ArtifactRow, Belief, LeaseRow, STATEMENT_CACHE_CHARS};
pub use store::{
    BackupReport, CHANGE_PAGE_MAX_EVENTS, ChangePage, ChangesFilter, LeaseReceipt, LeaseView,
    Manifest, Options, Receipt, Remember, Stats, Store, VerifyReport,
};
#[cfg(feature = "embeddings")]
pub use vector::Model2VecEmbedder;
pub use vector::{
    Embedder, EmbedderChoice, EmbeddingSpace, HashEmbedder, Quantization, VectorAnn, VectorIndex,
    build_embedder, rrf_fuse,
};
