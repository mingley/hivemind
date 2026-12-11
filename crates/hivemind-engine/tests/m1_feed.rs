//! M1 engine surfaces: [`Store::wait_for_offset`] and filtered [`Store::changes_since`].

use std::time::Duration;

use hivemind_core::{Actor, ClaimData, ClaimKind, Scope};
use hivemind_engine::{ChangesFilter, Durability, Error, Options, Remember, Store};

fn options() -> Options {
    Options {
        durability: Durability::NoFsync,
        ..Options::default()
    }
}

fn agent() -> Actor {
    Actor::agent("m1-feed-test")
}

fn scope(s: &str) -> Scope {
    s.parse().unwrap()
}

fn remember(
    store: &Store,
    kind: ClaimKind,
    statement: &str,
    scope: Scope,
) -> (u64, hivemind_core::ClaimId) {
    let receipt = store
        .remember(
            &agent(),
            Remember::new(ClaimData::new(kind, statement, scope)),
        )
        .unwrap();
    (receipt.offset, receipt.claim.unwrap())
}

#[test]
fn wait_for_offset_succeeds_once_projections_pass_min() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path(), options()).unwrap();
    let (offset, _) = remember(
        &store,
        ClaimKind::Fact,
        "wait_for_offset sees committed writes",
        scope("project:acme/wait"),
    );
    store
        .wait_for_offset(offset, Duration::from_millis(200))
        .expect("already applied offset must succeed immediately");
    assert!(store.next_offset() > offset);
}

#[test]
fn wait_for_offset_times_out_when_cursor_is_ahead() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path(), options()).unwrap();
    let ahead = store.next_offset();
    let err = store
        .wait_for_offset(ahead, Duration::from_millis(40))
        .expect_err("future offset with no writer must time out");
    assert!(
        matches!(err, Error::Timeout(_)),
        "expected Timeout, got {err:?}"
    );
}

#[test]
fn waiting_reader_observes_the_new_event_after_commit() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path(), options()).unwrap();
    let target = store.next_offset();
    std::thread::scope(|threads| {
        let reader = threads.spawn(|| {
            store
                .wait_for_offset(target, Duration::from_secs(2))
                .unwrap();
            store.events(target, 1).unwrap().pop().unwrap()
        });
        let (offset, id) = remember(
            &store,
            ClaimKind::Fact,
            "next committed event",
            scope("project:acme/wait"),
        );
        let (read_offset, event) = reader.join().unwrap();
        assert_eq!(read_offset, offset);
        assert_eq!(event.body.claim(), Some(id));
    });
}

#[test]
fn changes_since_filters_by_scope_and_claim() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path(), options()).unwrap();

    let (_, api_id) = remember(
        &store,
        ClaimKind::Fact,
        "API uses bearer tokens in Integration tests",
        scope("project:acme/api"),
    );
    let (_, web_id) = remember(
        &store,
        ClaimKind::Decision,
        "Web frontend ships on Fridays",
        scope("project:acme/web"),
    );
    let _ = remember(
        &store,
        ClaimKind::Solution,
        "Set OPENSSL_DIR for arm64 linking",
        scope("project:acme/api"),
    );

    let from = 0u64;
    let all = store
        .changes_since(from, 100, &ChangesFilter::default())
        .unwrap();
    assert!(all.len() >= 3);

    let api_only = store
        .changes_since(
            from,
            100,
            &ChangesFilter {
                scopes: Some(vec![scope("project:acme/api")]),
                ..ChangesFilter::default()
            },
        )
        .unwrap();
    assert!(!api_only.is_empty());
    assert!(api_only.iter().all(|(_, ev)| {
        ev.body
            .claim()
            .and_then(|id| store.get(&id, None))
            .is_some_and(|d| d.scope == scope("project:acme/api"))
    }));
    assert!(
        api_only
            .iter()
            .any(|(_, ev)| ev.body.claim() == Some(api_id))
    );
    assert!(
        api_only
            .iter()
            .all(|(_, ev)| ev.body.claim() != Some(web_id))
    );

    let one_claim = store
        .changes_since(
            from,
            100,
            &ChangesFilter {
                claims: Some(vec![web_id]),
                ..ChangesFilter::default()
            },
        )
        .unwrap();
    assert_eq!(one_claim.len(), 1);
    assert_eq!(one_claim[0].1.body.claim(), Some(web_id));

    let decisions = store
        .changes_since(
            from,
            100,
            &ChangesFilter {
                kinds: Some(vec![ClaimKind::Decision]),
                ..ChangesFilter::default()
            },
        )
        .unwrap();
    assert_eq!(decisions.len(), 1);
    assert_eq!(decisions[0].1.body.claim(), Some(web_id));

    let last_api = store
        .changes_since(
            one_claim[0].0,
            1,
            &ChangesFilter {
                scopes: Some(vec![scope("project:acme/api")]),
                ..ChangesFilter::default()
            },
        )
        .unwrap();
    assert_eq!(last_api.len(), 1);
    assert_eq!(last_api[0].0, one_claim[0].0 + 1);
}

#[test]
fn filtered_pages_keep_lifecycle_events_across_a_snapshot_and_codec_change() {
    let tmp = tempfile::tempdir().unwrap();
    let project = scope("project:api");
    let store = Store::open(tmp.path(), options()).unwrap();
    let (first, id) = remember(&store, ClaimKind::Fact, "first", project.clone());
    store.checkpoint().unwrap();
    drop(store);

    let opts = Options {
        event_codec: hivemind_engine::EventCodec::PostcardV1,
        ..options()
    };
    let store = Store::open(tmp.path(), opts).unwrap();
    store
        .acquire_lease(&agent(), "build", Duration::from_secs(60), None)
        .unwrap();
    remember(&store, ClaimKind::Fact, "different claim", project.clone());
    let update = store
        .invalidate(&agent(), id, None, "no longer current", None)
        .unwrap();
    let (last, last_id) = remember(&store, ClaimKind::Fact, "last", project.clone());
    remember(&store, ClaimKind::Fact, "outside project", Scope::Global);
    drop(store);

    let store = Store::open(tmp.path(), options()).unwrap();
    let filter = ChangesFilter {
        scopes: Some(vec![project]),
        claims: Some(vec![id, last_id]),
        kinds: Some(vec![ClaimKind::Fact]),
    };
    let expected = [first, update.offset, last];
    let page = store.changes_since_page(0, 10, &filter).unwrap();
    assert_eq!(
        page.events.iter().map(|(o, _)| *o).collect::<Vec<_>>(),
        expected
    );
    assert_eq!(page.next_offset, store.next_offset());
    let mut cursor = 0;
    for (offset, event) in page.events {
        let single = store.change_page(cursor, 1, &filter).unwrap();
        assert_eq!(single.events, [(offset, event)]);
        assert_eq!(single.next_offset, offset + 1);
        cursor = single.next_offset;
    }
    let tail = store.change_page(cursor, 1, &filter).unwrap();
    assert!(tail.events.is_empty());
    assert_eq!(tail.next_offset, store.next_offset());
}

#[test]
fn change_page_resumes_across_concurrent_commits_and_reopen() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path(), Options::default()).unwrap();
    let project = scope("project:acme/watch");
    let filter = ChangesFilter {
        scopes: Some(vec![project.clone()]),
        kinds: Some(vec![ClaimKind::Fact]),
        ..ChangesFilter::default()
    };
    remember(&store, ClaimKind::Fact, "out of scope", Scope::Global);
    let (first_offset, _) = remember(&store, ClaimKind::Fact, "first", project.clone());
    let (second_offset, _) = remember(&store, ClaimKind::Fact, "second", project.clone());
    remember(&store, ClaimKind::Decision, "out of kind", project.clone());

    let first = store.change_page(0, 1, &filter).unwrap();
    assert_eq!(first.events[0].0, first_offset);
    assert_eq!(first.next_offset, second_offset);
    assert_eq!(first.head_offset, 4);

    let (second, third_offset) = std::thread::scope(|threads| {
        let writer = threads.spawn(|| {
            let (third, _) = remember(&store, ClaimKind::Fact, "third", project.clone());
            remember(&store, ClaimKind::Fact, "nonmatching tail", Scope::Global);
            third
        });
        let second = store.change_page(first.next_offset, 1, &filter).unwrap();
        (second, writer.join().unwrap())
    });
    assert_eq!(second.events[0].0, second_offset);
    assert_eq!(second.next_offset, second_offset + 1);
    assert!((4..=6).contains(&second.head_offset));

    let remaining = store.change_page(second.next_offset, 10, &filter).unwrap();
    assert_eq!(
        remaining.events.iter().map(|(o, _)| *o).collect::<Vec<_>>(),
        [third_offset]
    );
    assert_eq!(remaining.next_offset, 6);
    assert_eq!(remaining.next_offset, remaining.head_offset);
    drop(store);

    let reopened = Store::open(tmp.path(), Options::default()).unwrap();
    let tail = reopened
        .change_page(remaining.next_offset, 1, &filter)
        .unwrap();
    assert!(tail.events.is_empty());
    assert_eq!(tail.next_offset, remaining.next_offset);
    let (_, id) = remember(&reopened, ClaimKind::Fact, "after restart", project);
    let resumed = reopened.change_page(tail.next_offset, 1, &filter).unwrap();
    assert_eq!(resumed.events[0].0, tail.next_offset);
    assert_eq!(resumed.events[0].1.body.claim(), Some(id));
}

#[test]
fn bounded_page_advances_even_when_every_event_in_the_batch_is_filtered() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path(), options()).unwrap();
    for _ in 0..1025 {
        store
            .acquire_lease(&agent(), "work", Duration::from_secs(60), None)
            .unwrap();
    }
    let (_, id) = remember(&store, ClaimKind::Fact, "match", Scope::Global);
    let filter = ChangesFilter {
        claims: Some(vec![id]),
        ..ChangesFilter::default()
    };
    let first = store.change_page(0, 1, &filter).unwrap();
    assert!(first.events.is_empty());
    assert_eq!(first.next_offset, 1024);
    assert_eq!(first.head_offset, 1026);
    let second = store.change_page(first.next_offset, 1, &filter).unwrap();
    assert_eq!(second.events[0].1.body.claim(), Some(id));
    assert_eq!(second.next_offset, first.head_offset);

    let many = store
        .change_page(0, usize::MAX, &ChangesFilter::default())
        .unwrap();
    assert_eq!(many.events.len(), 256);
    assert_eq!(many.next_offset, 256);
    let legacy = store.changes_since_page(0, 1, &filter).unwrap();
    assert_eq!(legacy.events[0].1.body.claim(), Some(id));
    assert_eq!(legacy.next_offset, legacy.head_offset);
    let zero = store.changes_since_page(10, 0, &filter).unwrap();
    assert!(zero.events.is_empty());
    assert_eq!(zero.next_offset, 10);
    let ahead = store.changes_since_page(2000, 1, &filter).unwrap();
    assert!(ahead.events.is_empty());
    assert_eq!(ahead.next_offset, 2000);
}

#[test]
fn byte_budget_keeps_the_first_deferred_event_for_the_next_page() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path(), options()).unwrap();
    for i in 0..24 {
        let mut data = ClaimData::new(ClaimKind::Fact, format!("record {i}"), Scope::Global);
        data.payload.insert(
            "detail".into(),
            "long build diagnostics ".repeat(2500).into(),
        );
        store.remember(&agent(), Remember::new(data)).unwrap();
    }
    let filter = ChangesFilter::default();
    let first = store.change_page(0, 256, &filter).unwrap();
    assert!(first.next_offset > 0 && first.next_offset < first.head_offset);
    assert_eq!(first.events.len() as u64, first.next_offset);
    let second = store.change_page(first.next_offset, 256, &filter).unwrap();
    assert_eq!(second.events[0].0, first.next_offset);
    assert_eq!(second.next_offset, first.head_offset);
}

#[test]
fn promoted_claim_matches_the_destination_scope() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path(), options()).unwrap();
    let actor = Actor::human("reviewer");
    let destination = scope("project:application");
    let original = store
        .remember(
            &actor,
            Remember::new(ClaimData::new(
                ClaimKind::Fact,
                "Share this verified result",
                scope("agent:reviewer"),
            )),
        )
        .unwrap();
    let promoted = store
        .promote(&actor, original.claim.unwrap(), destination.clone(), None)
        .unwrap();
    let page = store
        .change_page(
            0,
            100,
            &ChangesFilter {
                scopes: Some(vec![destination]),
                ..ChangesFilter::default()
            },
        )
        .unwrap();
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.events[0].0, promoted.offset);
    assert_eq!(page.events[0].1.body.claim(), promoted.claim);
}

#[cfg(feature = "async-notify")]
#[test]
fn subscription_coalesces_durable_commits_and_starts_at_the_latest_head() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path(), Options::default()).unwrap();
    remember(&store, ClaimKind::Fact, "before subscribing", Scope::Global);
    let mut receiver = store.subscribe_offsets();
    let from = *receiver.borrow_and_update();
    assert_eq!(from, 1);

    let mut request = Remember::new(ClaimData::new(
        ClaimKind::Fact,
        "after subscribing",
        Scope::Global,
    ));
    request.idempotency_key = Some("subscription-test".into());
    let remembered = store.remember(&agent(), request.clone()).unwrap();
    let lease = store
        .acquire_lease(&agent(), "work", Duration::from_secs(60), None)
        .unwrap();
    assert!(receiver.has_changed().unwrap());
    let head = *receiver.borrow_and_update();
    assert_eq!(head, lease.offset + 1);
    assert!(store.get(&remembered.claim.unwrap(), None).is_some());
    let read = store
        .change_page(from, 10, &ChangesFilter::default())
        .unwrap();
    assert_eq!(read.head_offset, head);
    assert_eq!(
        read.events
            .iter()
            .map(|(_, event)| event.id)
            .collect::<Vec<_>>(),
        [remembered.event, lease.event]
    );
    assert!(store.remember(&agent(), request).unwrap().replayed);
    assert!(!receiver.has_changed().unwrap());
}

#[test]
fn feed_taint_follows_the_returned_events_and_their_evidence() {
    use hivemind_core::{EdgeKind, EvidenceRef, Origin, Outcome};

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), options()).unwrap();
    let topic = scope("project:acme/ingest");
    let (clean_offset, clean) =
        remember(&store, ClaimKind::Fact, "Local observation", topic.clone());
    let mut external = ClaimData::new(ClaimKind::Fact, "External report", topic.clone());
    external.provenance.origin = Origin::External;
    let external = store.remember(&agent(), Remember::new(external)).unwrap();
    let tainted_at = |offset| store.events_taint_session(&store.events(offset, 1).unwrap());
    assert!(!tainted_at(clean_offset));
    assert!(tainted_at(external.offset));

    let mut derived = ClaimData::new(ClaimKind::Fact, "Derived report", topic);
    derived
        .provenance
        .derived_from
        .push(external.claim.unwrap());
    let derived = store.remember(&agent(), Remember::new(derived)).unwrap();
    assert!(tainted_at(derived.offset));

    let edge = store
        .link(
            &agent(),
            clean,
            external.claim.unwrap(),
            EdgeKind::Related,
            None,
            Vec::new(),
            None,
        )
        .unwrap();
    assert!(tainted_at(edge.offset));
    let (hash, receipt) = store
        .put_artifact(&agent(), b"status", None, None, Origin::External)
        .unwrap();
    assert!(tainted_at(receipt.unwrap().offset));
    let feedback = store
        .feedback(
            &agent(),
            clean,
            Outcome::Helpful,
            None,
            vec![EvidenceRef::Artifact(hash)],
            None,
        )
        .unwrap();
    assert!(tainted_at(feedback.offset));
    assert!(!store.events_taint_session(&[]));
}
