use std::time::Duration;

use hivemind::service::Service;
use hivemind_core::Actor;
use hivemind_engine::{Durability, Options, Store};
use serde_json::{Value, json};

fn open(path: &std::path::Path) -> Service {
    Service::new(
        Store::open(
            path,
            Options {
                durability: Durability::NoFsync,
                ..Options::default()
            },
        )
        .unwrap(),
    )
}

fn remember(service: &Service, scope: &str) -> Value {
    service
        .dispatch("remember", json!({"scope":scope, "statement":"feed test"}))
        .unwrap()
}

#[test]
fn a_worker_can_follow_preference_updates_from_its_initial_context() {
    let dir = tempfile::tempdir().unwrap();
    let svc = open(dir.path());
    let first = svc
        .dispatch(
            "remember",
            json!({
                "scope": "project:demo", "kind": "preference", "statement": "Use the local timezone"
            }),
        )
        .unwrap();
    let filters = json!({"scopes": ["project:demo"], "kinds": ["preference"]});
    let recall = svc
        .dispatch("recall", json!({"query": "", "scopes": ["project:demo"]}))
        .unwrap();
    let brief = svc
        .dispatch("brief", json!({"scopes": ["project:demo"]}))
        .unwrap();
    assert_eq!(recall["cards"][0]["id"], first["claim"]);
    assert_eq!(brief["as_of_offset"], recall["as_of_offset"]);
    assert_eq!(brief["store_id"], recall["store_id"]);

    remember(&svc, "project:elsewhere");
    let updated = svc
        .dispatch(
            "remember",
            json!({
                "scope": "project:demo", "kind": "preference", "statement": "Use UTC",
                "supersedes": [first["claim"]]
            }),
        )
        .unwrap();
    let page = svc
        .dispatch(
            "watch_changes",
            json!({
                "store_id": recall["store_id"], "from": recall["as_of_offset"], "filter": filters
            }),
        )
        .unwrap();
    assert_eq!(page["events"].as_array().unwrap().len(), 1);
    assert_eq!(page["events"][0]["event"]["id"], updated["event"]);
    assert_eq!(
        page["events"][0]["event"]["body"]["supersedes"][0],
        first["claim"]
    );
    let current = svc
        .dispatch("recall", json!({"query":"", "scopes":["project:demo"]}))
        .unwrap();
    assert_eq!(current["cards"][0]["id"], updated["claim"]);
    assert_eq!(current["as_of_offset"], page["next_offset"]);
}

#[test]
fn filtered_pages_resume_at_first_unscanned_event_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let service = open(dir.path());
    for scope in ["project:a", "project:b", "project:a", "project:b"] {
        remember(&service, scope);
    }
    let params = json!({"from":0, "limit":1, "filter":{"scopes":["project:a"]}});
    let old = service.dispatch("changes_since", params.clone()).unwrap();
    let first = service.dispatch("watch_changes", params.clone()).unwrap();
    assert_eq!(old["events"], first["events"]);
    assert_eq!(old["next_offset"], 1);
    assert_eq!(first["next_offset"], 1);
    assert_eq!(first["head_offset"], 4);
    assert_eq!(first["events"][0]["offset"], 0);
    drop(service);

    let service = open(dir.path());
    let mut continuation = params;
    continuation["store_id"] = first["store_id"].clone();
    continuation["from"] = first["next_offset"].clone();
    let second = service
        .dispatch("watch_changes", continuation.clone())
        .unwrap();
    assert_eq!(second["events"][0]["offset"], 2);
    continuation["from"] = second["next_offset"].clone();
    let third = service.dispatch("watch_changes", continuation).unwrap();
    assert_eq!(third["events"], json!([]));
    assert_eq!(third["next_offset"], 4);

    for invalid in [
        json!({}),
        json!({"from":5}),
        json!({"from":0,"limit":0}),
        json!({"from":0,"limit":257}),
        json!({"from":4,"wait_ms":20001}),
        json!({"from":4,"store_id":"different"}),
    ] {
        assert!(
            service.dispatch("watch_changes", invalid.clone()).is_err(),
            "{invalid}"
        );
    }
    for probe in [json!({"from":5}), json!({"from":0,"limit":0})] {
        assert_eq!(
            service.dispatch("changes_since", probe).unwrap(),
            json!({"next_offset":4,"events":[]})
        );
    }
}

#[test]
fn idle_async_watch_leaves_the_blocking_pool_free_and_wakes_on_a_matching_write() {
    let dir = tempfile::tempdir().unwrap();
    let service = open(dir.path());
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap()
        .block_on(async {
            let watch = service.dispatch_async_with_principal(
                "watch_changes",
                json!({"from":0,"wait_ms":2000,"filter":{"scopes":["project:match"]}}),
                None,
            );
            let writes = async {
                tokio::task::yield_now().await;
                // The runtime has only one blocking worker. It stays available to other requests.
                tokio::time::timeout(Duration::from_secs(1), tokio::task::spawn_blocking(|| ()))
                    .await
                    .unwrap()
                    .unwrap();
                remember(&service, "project:noise");
                tokio::time::sleep(Duration::from_millis(5)).await;
                remember(&service, "project:match")
            };
            let (page, receipt) = tokio::join!(watch, writes);
            let page = page.unwrap();
            assert_eq!(page["events"][0]["offset"], receipt["offset"]);
            assert_eq!(page["next_offset"], 2);
            // Dropping a pending long poll leaves its cursor reusable.
            let tail = json!({"from":2,"wait_ms":20000});
            let idle = service.dispatch_async_with_principal("watch_changes", tail, None);
            assert!(
                tokio::time::timeout(Duration::from_millis(5), idle)
                    .await
                    .is_err()
            );
            remember(&service, "project:match");
            let resumed = service
                .dispatch("watch_changes", json!({"from":2}))
                .unwrap();
            assert_eq!(resumed["events"][0]["offset"], 2);
        });
}

#[tokio::test]
async fn unrelated_appends_keep_the_original_deadline_and_advance_the_cursor() {
    let dir = tempfile::tempdir().unwrap();
    let service = open(dir.path());
    remember(&service, "project:noise");
    let watch = service.dispatch_async_with_principal(
        "watch_changes",
        json!({"from":0, "wait_ms":50, "filter":{"scopes":["project:quiet"]}}),
        None,
    );
    let noise = async {
        loop {
            tokio::time::sleep(Duration::from_millis(5)).await;
            remember(&service, "project:noise");
        }
    };
    let page = tokio::select! {
        page = tokio::time::timeout(Duration::from_secs(3), watch) => page.unwrap().unwrap(),
        () = noise => unreachable!("noise stops when the watch completes"),
    };
    assert_eq!(page["events"], json!([]));
    assert!(page["next_offset"].as_u64().unwrap() > 0);
    assert_eq!(page["head_offset"], page["next_offset"]);
}

#[tokio::test]
async fn bounded_filtered_backlog_returns_progress_before_parking() {
    let dir = tempfile::tempdir().unwrap();
    let service = open(dir.path());
    let actor = Actor::agent("lease-writer");
    for i in 0..1100 {
        service
            .store()
            .acquire_lease(&actor, &i.to_string(), Duration::from_secs(30), None)
            .unwrap();
    }
    let receipt = remember(&service, "project:target");
    let mut params = json!({"from":0, "filter":{"scopes":["project:target"]}, "wait_ms":20000});
    let first = tokio::time::timeout(
        Duration::from_secs(2),
        service.dispatch_async_with_principal("watch_changes", params.clone(), None),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(first["events"], json!([]));
    let next = first["next_offset"].as_u64().unwrap();
    assert!(next > 0 && next < first["head_offset"].as_u64().unwrap());
    params["from"] = next.into();
    let second = service.dispatch("watch_changes", params).unwrap();
    assert_eq!(second["events"][0]["offset"], receipt["offset"]);
}

#[tokio::test]
async fn raw_pages_taint_only_sessions_that_received_untrusted_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let service = open(dir.path());
    service
        .dispatch(
            "remember",
            json!({"scope":"project:outside", "origin":"external","statement":"external evidence"}),
        )
        .unwrap();
    for (method, filter, session, expected) in [
        ("changes_since", json!({}), "poller", "external"),
        ("watch_changes", json!({}), "watcher", "external"),
        (
            "watch_changes",
            json!({"scopes":["project:other"]}),
            "quiet",
            "agent",
        ),
    ] {
        let actor = json!({"principal":"spoofed", "session":session});
        let feed = json!({"from":0,"limit":1,"actor":actor,"filter":filter});
        service
            .dispatch_async_with_principal(method, feed, Some("reader"))
            .await
            .unwrap();
        let new_claim = service
            .dispatch_with_principal(
                "remember",
                json!({
                    "actor":{"session":session},"statement":"follow-up","scope":"project:test"
                }),
                Some("reader"),
            )
            .unwrap();
        let id = service
            .store()
            .resolve(new_claim["claim"].as_str().unwrap())
            .unwrap();
        assert_eq!(
            service
                .store()
                .get(&id, None)
                .unwrap()
                .provenance
                .origin
                .to_string(),
            expected
        );
    }
}
