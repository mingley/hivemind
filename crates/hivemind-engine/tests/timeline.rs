use hivemind_core::{
    Actor, ClaimData, ClaimId, ClaimKind, EVENT_VERSION, Event, EventBody, EventId, RetractReason,
    Scope, Status, Timestamp,
};
use hivemind_engine::{
    Durability, Options, Query, RecordedWindow, Remember, Store, encode, log::Log,
};

fn write_timeline(
    tmp: &tempfile::TempDir,
    scope: &Scope,
    start: Timestamp,
    days: &[i64],
) -> Vec<ClaimId> {
    drop(Store::open(tmp.path(), Options::default()).unwrap());
    let (mut log, _) = Log::open(
        &tmp.path().join("log"),
        Durability::NoFsync,
        hivemind_engine::log::DEFAULT_SEGMENT_BYTES,
        |_, _| Ok(()),
    )
    .unwrap();
    let mut ids = Vec::new();
    for (i, &day) in days.iter().enumerate() {
        let id = ClaimId::generate();
        let mut data = ClaimData::new(
            ClaimKind::Decision,
            format!("Billing decision {i}"),
            scope.clone(),
        );
        data.about.push("service:billing".into());
        let event = Event {
            v: EVENT_VERSION,
            id: EventId::generate(),
            recorded_at: start.plus_days(day),
            actor: Actor::agent("writer"),
            idempotency_key: None,
            body: EventBody::ClaimAsserted {
                claim: id,
                supersedes: if i == 3 { vec![ids[1]] } else { vec![] },
                data: Box::new(data),
            },
        };
        log.append(&[encode(&event).unwrap()]).unwrap();
        ids.push(id);
    }
    ids
}

#[test]
fn timeline_selects_by_assertion_time_before_the_limit_and_uses_log_order_for_ties() {
    let tmp = tempfile::tempdir().unwrap();
    let start = Timestamp::parse_lookback("2026-11-01", Timestamp::now()).unwrap();
    let scope: Scope = "project:billing".parse().unwrap();
    // The clock moves backwards on the second record and the first two
    // chronological records have the same timestamp.
    let ids = write_timeline(&tmp, &scope, start, &[3, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
    let store = Store::open(tmp.path(), Options::default()).unwrap();
    let query = Query {
        timeline: true,
        about: vec!["service:billing".into()],
        limit: Some(2),
        now: Some(start.plus_days(10)),
        ..Query::default()
    };
    let result = store.recall(&query);
    assert_eq!(result.matched, 12);
    assert_eq!(result.ranking, "recorded-at-asc");
    assert_eq!(
        result.cards.iter().map(|c| c.id).collect::<Vec<_>>(),
        ids[1..3]
    );
    assert_eq!(result.cards[0].status, Status::Superseded);

    // Day three is a tie between docs 0 and 5. A reverse log scan alone
    // would pick the day-two claim instead of doc 0.
    let newest = store.recall(&Query {
        latest: true,
        recorded: RecordedWindow::new(None, Some(start.plus_days(4))).unwrap(),
        ..query.clone()
    });
    assert_eq!(newest.ranking, "recorded-at-desc");
    assert_eq!((newest.matched, newest.omitted), (6, 4));
    assert_eq!([newest.cards[0].id, newest.cards[1].id], [ids[5], ids[0]]);

    // [November 1, November 3) contains both day-zero assertions and the
    // replacement on day one. Neighbors must respect the same boundaries.
    let window = RecordedWindow::parse(Some("2d"), Some("2026-11-03"), start.plus_days(2)).unwrap();
    let filtered = store.recall(&Query {
        recorded: window,
        about: Vec::new(),
        limit: Some(20),
        temporal_neighbors: Some(20),
        ..query.clone()
    });
    assert_eq!(
        filtered.cards.iter().map(|c| c.id).collect::<Vec<_>>(),
        ids[1..4]
    );
    // Seeking by offset remains valid after a clock rollback. The first
    // tied record falls outside the offset range, even for neighbor expansion.
    let resumed = store.recall(&Query {
        recorded: window,
        scopes: vec![scope],
        about: Vec::new(),
        since_offset: Some(2),
        temporal_neighbors: Some(20),
        ..query.clone()
    });
    assert_eq!(resumed.matched, 2);
    assert_eq!([resumed.cards[0].id, resumed.cards[1].id], [ids[2], ids[3]]);
    let live = store.recall(&Query {
        timeline: false,
        latest: true,
        recorded: window,
        ..query
    });
    assert_eq!(live.matched, 2);
    assert_eq!([live.cards[0].id, live.cards[1].id], [ids[3], ids[2]]);
    assert!(live.cards.iter().all(|c| c.status == Status::Active));
}

#[test]
fn ordered_scopes_intersect_offset_and_recording_bounds_including_ties() {
    let tmp = tempfile::tempdir().unwrap();
    let start = Timestamp::parse_lookback("2026-11-01", Timestamp::now()).unwrap();
    let scope: Scope = "project:billing".parse().unwrap();
    let ids = write_timeline(&tmp, &scope, start, &[0, 1, 1, 2, 2, 3, 3]);
    let store = Store::open(tmp.path(), Options::default()).unwrap();
    let query = Query {
        scopes: vec![scope],
        timeline: true,
        recorded: RecordedWindow::new(Some(start.plus_days(1)), Some(start.plus_days(3))).unwrap(),
        limit: Some(1),
        ..Query::default()
    };
    let oldest = store.recall(&query);
    assert_eq!((oldest.matched, oldest.omitted), (4, 3));
    assert_eq!(oldest.cards[0].id, ids[1]);
    let newest = store.recall(&Query {
        latest: true,
        since_offset: Some(2),
        ..query.clone()
    });
    assert_eq!((newest.matched, newest.omitted), (3, 2));
    assert_eq!(newest.cards[0].id, ids[4]);
    let past_end = store.recall(&Query {
        since_offset: Some(6),
        ..query
    });
    assert_eq!((past_end.matched, past_end.omitted), (0, 0));
}

#[test]
fn ordered_pages_count_visible_claims_across_status_changes_and_replay() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path(), Options::default()).unwrap();
    let actor = Actor::agent("writer");
    let a: Scope = "project:a".parse().unwrap();
    let b: Scope = "project:b".parse().unwrap();
    let write = |scope: &Scope, text: &str, supersedes| {
        let mut req = Remember::new(ClaimData::new(ClaimKind::Fact, text, scope.clone()));
        req.supersedes = supersedes;
        store.remember(&actor, req).unwrap().claim.unwrap()
    };
    let old = write(&a, "Old build rule", vec![]);
    let invalid = write(&b, "Temporary rule", vec![]);
    let current = write(&a, "Current rule", vec![old]);
    let wrong = write(&a, "Incorrect rule", vec![]);
    let erased = write(&a, "Draft rule", vec![]);
    store
        .retract(&actor, wrong, RetractReason::Wrong, "typo", None, None)
        .unwrap();
    store
        .invalidate(&actor, invalid, None, "expired", None)
        .unwrap();
    store.forget(&actor, old, "obsolete", None).unwrap();
    store.forget(&actor, erased, "unused", None).unwrap();
    let cursor = store.next_offset();
    let newest_a = write(&a, "Recently added", vec![]);
    let newest_b = write(&b, "Last addition", vec![]);

    let check = |store: &Store| {
        for (scopes, history, from, count, newest) in [
            (vec![], false, None, 3, newest_b),
            (vec![], true, None, 5, newest_b),
            (vec![a.clone()], false, None, 2, newest_a),
            (vec![a.clone()], true, None, 3, newest_a),
            (vec![b.clone()], false, None, 1, newest_b),
            (vec![b.clone()], true, None, 2, newest_b),
            // A cursor is an event offset, independent of omitted lifecycle records.
            (vec![], true, Some(cursor - 1), 2, newest_b),
            (vec![a.clone()], true, Some(cursor), 1, newest_a),
        ] {
            for latest in [true, false] {
                let query = Query {
                    scopes: scopes.clone(),
                    timeline: history,
                    latest,
                    since_offset: from,
                    now: Some(Timestamp::now()),
                    limit: Some(1),
                    ..Query::default()
                };
                let page = store.recall(&query);
                assert_eq!((page.matched, page.omitted), (count, count - 1));
                if latest {
                    assert_eq!(page.cards[0].id, newest);
                }
                let all = store.recall(&Query {
                    min_score: Some(0.0),
                    ..query
                });
                assert_eq!(
                    serde_json::to_value(page).unwrap(),
                    serde_json::to_value(all).unwrap()
                );
            }
        }
        let empty = store.recall(&Query {
            timeline: true,
            scopes: vec![a.clone()],
            since_offset: Some(cursor + 1),
            ..Query::default()
        });
        assert_eq!((empty.matched, empty.omitted), (0, 0));
        let earliest = store.recall(&Query {
            timeline: true,
            scopes: vec![a.clone()],
            limit: Some(1),
            ..Query::default()
        });
        assert_eq!(earliest.cards[0].id, current);
    };
    check(&store);
    drop(store);
    check(&Store::open(tmp.path(), Options::default()).unwrap());
}

#[test]
fn time_selection_agrees_with_scoring_all_matches_in_interleaved_scopes() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path(), Options::default()).unwrap();
    let actor = Actor::agent("writer");
    let a: Scope = "project:a".parse().unwrap();
    let b: Scope = "project:b".parse().unwrap();
    let mut ids = Vec::new();
    for i in 0..24 {
        let scope = if i % 2 == 0 { &a } else { &b };
        let mut data = ClaimData::new(ClaimKind::Fact, format!("build choice {i}"), scope.clone());
        data.about.push("service:build".into());
        let os = ["linux", "macos", "win", "ios", "android", "darwin"][i % 6];
        data.applies_when.insert("os".into(), os.into());
        ids.push(
            store
                .remember(&actor, Remember::new(data))
                .unwrap()
                .claim
                .unwrap(),
        );
    }
    store.forget(&actor, ids[23], "obsolete", None).unwrap();
    let query = Query {
        scopes: vec![b.clone(), a, b],
        context: [("os".into(), "macos".into())].into(),
        latest: true,
        limit: Some(2),
        now: Some(Timestamp::now()),
        ..Query::default()
    };
    let page = store.recall(&query);
    assert_eq!((page.matched, page.omitted), (7, 5));
    assert_eq!([page.cards[0].id, page.cards[1].id], [ids[19], ids[17]]);
    for latest in [false, true] {
        for text in ["", "service:build"] {
            for (limit, budget) in [(0, 1000), (3, 1), (4, 1000)] {
                let request = Query {
                    timeline: true,
                    latest,
                    include_inapplicable: true,
                    entity_boost: true,
                    text: text.into(),
                    limit: Some(limit),
                    budget_tokens: Some(budget),
                    ..query.clone()
                };
                let fast = store.recall(&request);
                assert_eq!(fast.matched, 23);
                // A score floor forces the full scoring path. Compare flags,
                // exact scores, ordering, budget accounting and result counts.
                let all = store.recall(&Query {
                    min_score: Some(0.0),
                    ..request
                });
                assert_eq!(
                    serde_json::to_value(fast).unwrap(),
                    serde_json::to_value(all).unwrap()
                );
            }
        }
    }
}

#[test]
fn rejects_invalid_or_reversed_recording_bounds() {
    let now = Timestamp::now();
    assert!(RecordedWindow::new(Some(Timestamp::from_millis(-1)), None).is_err());
    assert!(RecordedWindow::parse(Some("yesterdayish"), None, now).is_err());
    assert!(RecordedWindow::parse(Some("1d"), Some("2d"), now).is_err());
    assert!(RecordedWindow::parse(Some("2026-11-01"), Some("2026-11-01"), now).is_err());
}
