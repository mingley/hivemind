use hivemind_core::{
    Actor, ClaimData, ClaimId, ClaimKind, EVENT_VERSION, Event, EventBody, EventId, Scope, Status,
    Timestamp,
};
use hivemind_engine::{Durability, Options, Query, RecordedWindow, Store, encode, log::Log};

#[test]
fn timeline_selects_by_assertion_time_before_the_limit_and_uses_log_order_for_ties() {
    let tmp = tempfile::tempdir().unwrap();
    drop(Store::open(tmp.path(), Options::default()).unwrap());
    let (mut log, _) = Log::open(
        &tmp.path().join("log"),
        Durability::NoFsync,
        hivemind_engine::log::DEFAULT_SEGMENT_BYTES,
        |_, _| Ok(()),
    )
    .unwrap();
    let start = Timestamp::parse_lookback("2026-11-01", Timestamp::now()).unwrap();
    let scope: Scope = "project:billing".parse().unwrap();
    let mut ids = Vec::new();
    // The clock moves backwards on the second record and the first two
    // chronological records have the same timestamp.
    for (i, day) in [3, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9].into_iter().enumerate() {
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
    drop(log);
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
    let live = store.recall(&Query {
        timeline: false,
        recorded: window,
        ..query
    });
    assert_eq!(live.matched, 2);
    assert!(live.cards.iter().all(|c| c.status == Status::Active));
}

#[test]
fn rejects_invalid_or_reversed_recording_bounds() {
    let now = Timestamp::now();
    assert!(RecordedWindow::new(Some(Timestamp::from_millis(-1)), None).is_err());
    assert!(RecordedWindow::parse(Some("yesterdayish"), None, now).is_err());
    assert!(RecordedWindow::parse(Some("1d"), Some("2d"), now).is_err());
    assert!(RecordedWindow::parse(Some("2026-11-01"), Some("2026-11-01"), now).is_err());
}
