//! Claim writes guarded by a lease share the log's ordering with handoffs.

use std::sync::Barrier;
use std::thread;
use std::time::Duration;

use hivemind_core::{Actor, ClaimData, ClaimKind, Status};
use hivemind_engine::{Durability, Error, Options, Remember, Store};
use tempfile::tempdir;

const ITEM: &str = "wi:parser";
const TTL: Duration = Duration::from_secs(60);

fn fact(statement: &str) -> Remember {
    Remember::new(ClaimData::new(
        ClaimKind::Fact,
        statement,
        "project:demo".parse().unwrap(),
    ))
}

#[test]
fn absent_invalid_foreign_released_and_expired_fences_never_append() {
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path(), Options::default()).unwrap();
    let owner = Actor::agent("owner");
    let write = |actor: &Actor, item: &str, token| {
        store.remember_with_lease(actor, fact("Parser ready"), None, item, token)
    };
    assert!(matches!(write(&owner, " ", 1), Err(Error::Invalid(_))));
    assert!(matches!(write(&owner, ITEM, 1), Err(Error::NotFound(_))));
    let grant = store.acquire_lease(&owner, ITEM, TTL, None).unwrap();
    let token = grant.lease.token;
    assert!(matches!(write(&owner, ITEM, 0), Err(Error::Conflict(_))));
    assert!(matches!(
        write(&Actor::agent("other"), ITEM, token),
        Err(Error::Conflict(_))
    ));
    store.release_lease(&owner, ITEM, token).unwrap();
    assert!(matches!(
        write(&owner, ITEM, token),
        Err(Error::Conflict(_))
    ));
    let brief = store
        .acquire_lease(&owner, ITEM, Duration::from_millis(1), None)
        .unwrap();
    thread::sleep(Duration::from_millis(10));
    assert!(matches!(
        write(&owner, ITEM, brief.lease.token),
        Err(Error::Conflict(_))
    ));
    assert_eq!(store.next_offset(), 3);
}

#[test]
fn guarded_create_replays_the_original_receipt_after_handoff_and_reopen() {
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path(), Options::default()).unwrap();
    let owner = Actor::agent("owner");
    let grant = store.acquire_lease(&owner, ITEM, TTL, None).unwrap();
    let token = grant.lease.token;
    let guard = Some("component:parser");
    let mut request = fact("Parser ready");
    request.idempotency_key = Some("seed".into());
    let first = store
        .remember_with_lease(&owner, request.clone(), guard, " wi:parser ", token)
        .unwrap();
    let id = first.claim.unwrap();
    assert!(matches!(
        store.remember_with_lease(&owner, fact("Duplicate"), guard, ITEM, token),
        Err(Error::EntityExists { claim, .. }) if claim == id
    ));
    store.release_lease(&owner, ITEM, token).unwrap();
    store
        .acquire_lease(&Actor::agent("other"), ITEM, TTL, None)
        .unwrap();
    drop(store);

    let store = Store::open(dir.path(), Options::default()).unwrap();
    assert!(matches!(
        store.remember_with_lease(&owner, fact("Stale"), guard, ITEM, token),
        Err(Error::Conflict(_))
    ));
    let retry = store
        .remember_with_lease(&owner, request, guard, ITEM, token)
        .unwrap();
    assert!(retry.replayed);
    assert_eq!(retry.event, first.event);
    assert_eq!(retry.offset, first.offset);
    assert_eq!(retry.claim, Some(id));
    assert_eq!(store.next_offset(), 4);
}

#[test]
fn reacquiring_as_the_same_principal_fences_out_stale_supersessions() {
    let dir = tempdir().unwrap();
    let store = Store::open(dir.path(), Options::default()).unwrap();
    let owner = Actor::agent("owner");
    let old = store
        .acquire_lease(&owner, ITEM, TTL, None)
        .unwrap()
        .lease
        .token;
    let id = store
        .remember_with_lease(&owner, fact("Draft"), None, ITEM, old)
        .unwrap()
        .claim
        .unwrap();
    let new = store
        .acquire_lease(&owner, ITEM, TTL, None)
        .unwrap()
        .lease
        .token;
    let mut update = fact("Reviewed");
    update.supersedes.push(id);
    assert!(matches!(
        store.remember_with_lease(&owner, update.clone(), None, ITEM, old),
        Err(Error::Conflict(_))
    ));
    assert_eq!(store.get(&id, None).unwrap().status, Status::Active);
    store
        .remember_with_lease(&owner, update, None, ITEM, new)
        .unwrap();
    assert_eq!(store.get(&id, None).unwrap().status, Status::Superseded);
    assert_eq!(store.next_offset(), 4);
}

#[test]
fn concurrent_acquisitions_return_their_own_lease_generation() {
    let dir = tempdir().unwrap();
    let store = Store::open(
        dir.path(),
        Options {
            durability: Durability::NoFsync,
            ..Options::default()
        },
    )
    .unwrap();
    let owner = Actor::agent("owner");
    let start = Barrier::new(4);
    thread::scope(|threads| {
        for _ in 0..4 {
            threads.spawn(|| {
                start.wait();
                for _ in 0..16 {
                    let receipt = store.acquire_lease(&owner, ITEM, TTL, None).unwrap();
                    // Every event in this store acquires the same lease.
                    assert_eq!(receipt.lease.token, receipt.offset + 1);
                }
            });
        }
    });
}
