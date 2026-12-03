use std::sync::Arc;

use hivemind_core::{Actor, ClaimData, ClaimId, ClaimKind, Scope, Timestamp};
use hivemind_engine::{Durability, HashEmbedder, Options, Query, Remember, Store};

fn options() -> Options {
    Options {
        durability: Durability::NoFsync,
        ..Options::default()
    }
}

fn remember(store: &Store, scope: &Scope, keys: &[&str], text: &str) -> ClaimId {
    let mut data = ClaimData::new(ClaimKind::Fact, text, scope.clone());
    data.about = keys.iter().map(|s| s.to_string()).collect();
    store
        .remember(&Actor::human("author"), Remember::new(data))
        .unwrap()
        .claim
        .unwrap()
}

#[test]
fn entity_and_scope_postings_preserve_order_scores_and_history_across_replay() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), options()).unwrap();
    let app: Scope = "project:app".parse().unwrap();
    let team: Scope = "team:infra".parse().unwrap();
    let other: Scope = "project:other".parse().unwrap();
    let actor = Actor::human("author");
    let both = remember(&store, &app, &["pkg:A", "file:B", "pkg:A"], "widget config");
    let old = remember(&store, &app, &["pkg:A"], "widget transport");
    let promoted = store
        .promote(&actor, old, team.clone(), None)
        .unwrap()
        .claim
        .unwrap();
    let outside = remember(&store, &other, &["file:B"], "widget library");
    let forgotten = remember(&store, &app, &["file:B", "private:C"], "obsolete widget");
    remember(
        &store,
        &app,
        &["pkg:a"],
        "widget with a distinct case-sensitive key",
    );
    for i in 0..100 {
        remember(&store, &team, &[], &format!("widget rollout {i}"));
    }
    store
        .forget(&actor, forgotten, "remove obsolete notes", None)
        .unwrap();
    let now = Timestamp::now();

    let check = |store: &Store| {
        assert_eq!(store.stats().entities, 3);
        assert_eq!(
            store
                .recall(&Query {
                    about: vec!["private:C".into()],
                    include_history: true,
                    ..Query::default()
                })
                .matched,
            0
        );
        for history in [false, true] {
            for scopes in [
                vec![app.clone()],
                vec![app.clone(), team.clone(), app.clone()],
                vec![],
            ] {
                // The vector paths use the same full-scope ranks as a search
                // without an entity filter; the filter must not alter scores.
                for (text, query_vector) in [
                    ("", Some(vec![])),
                    ("widget", Some(vec![])),
                    ("", Some(vec![1.0; 16])),
                    ("widget", Some(vec![1.0; 16])),
                ] {
                    let query = Query {
                        text: text.into(),
                        scopes: scopes.clone(),
                        include_history: history,
                        query_vector,
                        vector_limit: Some(200),
                        limit: Some(200),
                        budget_tokens: Some(100_000),
                        now: Some(now),
                        ..Query::default()
                    };
                    let all = store.recall(&query);
                    for (keys, ids) in [
                        (vec!["pkg:A"], vec![old, promoted, both]),
                        (
                            vec!["file:B", "pkg:A", "unknown", "pkg:A"],
                            vec![old, promoted, both, outside],
                        ),
                    ] {
                        let expected: Vec<_> = all
                            .cards
                            .iter()
                            .filter(|c| ids.contains(&c.id))
                            .map(|c| (c.id, c.score.to_bits()))
                            .collect();
                        let result = store.recall(&Query {
                            about: keys.into_iter().map(str::to_owned).collect(),
                            ..query.clone()
                        });
                        let actual: Vec<_> = result
                            .cards
                            .iter()
                            .map(|c| (c.id, c.score.to_bits()))
                            .collect();
                        assert_eq!(actual, expected);
                        assert_eq!(result.matched, expected.len());
                        assert_eq!(result.omitted, 0);
                    }
                }
            }
        }
        let scoped = store.recall(&Query {
            scopes: vec![app.clone(), app.clone()],
            include_history: true,
            ..Query::default()
        });
        assert_eq!(scoped.matched, 3);
        assert!(
            scoped
                .cards
                .iter()
                .all(|c| c.scope == app && c.id != forgotten)
        );
    };

    store.set_embedder(Arc::new(HashEmbedder::new(16))).unwrap();
    check(&store);
    drop(store);
    let reopened = Store::open(dir.path(), options()).unwrap();
    reopened
        .set_embedder(Arc::new(HashEmbedder::new(16)))
        .unwrap();
    check(&reopened);
}

#[test]
fn temporal_neighbors_obey_scope_and_entity_constraints() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path(), options()).unwrap();
    let app: Scope = "project:app".parse().unwrap();
    let seed = remember(&store, &app, &["module"], "unique-failure-code");
    remember(&store, &Scope::Global, &["module"], "unrelated scope");
    remember(&store, &app, &["other"], "unrelated entity");
    let neighbor = remember(&store, &app, &["module"], "applies a migration");
    let result = store.recall(&Query {
        text: "unique-failure-code".into(),
        about: vec!["module".into()],
        scopes: vec![app],
        temporal_neighbors: Some(usize::MAX),
        ..Query::default()
    });
    let ids: Vec<_> = result.cards.iter().map(|c| c.id).collect();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&seed) && ids.contains(&neighbor));
}
