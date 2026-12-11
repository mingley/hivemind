use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use hivemind_core::{ClaimId, EventBody, Scope};
use hivemind_engine::{DEFAULT_EXPAND_TOP, Query, Store};
use serde::Serialize;

use super::{Rng, report};

struct Probe {
    id: ClaimId,
    scope: Scope,
    about: String,
    words: String,
}

/// Sample across the whole log, including different scopes within each stratum.
fn probes(store: &Store, end: usize) -> Vec<Probe> {
    let mut rng = Rng(0xA076_1D64_78BD_642F);
    let count = end.min(200);
    (0..count)
        .filter_map(|i| {
            let start = i * end / count;
            let stop = (i + 1) * end / count;
            let offset = start + rng.below(stop - start);
            let (_, event) = store.events(offset as u64, 1).unwrap().pop()?;
            let EventBody::ClaimAsserted { claim, data, .. } = event.body else {
                return None;
            };
            Some(Probe {
                id: claim,
                about: data.about.into_iter().next()?,
                scope: data.scope,
                words: data
                    .statement
                    .split_whitespace()
                    .take(3)
                    .collect::<Vec<_>>()
                    .join(" "),
            })
        })
        .collect()
}

fn measure<I, O: Serialize>(label: &str, inputs: &[I], operation: impl Fn(&I) -> O) -> Duration {
    let mut times = Vec::with_capacity(inputs.len());
    let mut digest = blake3::Hasher::new();
    for input in inputs {
        let start = Instant::now();
        let result = operation(input);
        times.push(start.elapsed());
        // Hash whole responses after the timed call. Counts, full card order,
        // float scores and expansions can be compared across builds on one log.
        serde_json::to_writer(&mut digest, &result).unwrap();
        digest.update(b"\n");
    }
    println!("  {label} result digest: {}", digest.finalize());
    report(label, &mut times)
}

pub(super) fn run(store: &Store, check: bool) {
    let end = store.next_offset();
    let probes = probes(store, end as usize);
    assert!(
        !probes.is_empty(),
        "fixture needs assertions with an entity"
    );
    // Keep score decay identical when the same fixture is read on another run.
    let now = Some(store.events(end - 1, 1).unwrap()[0].1.recorded_at);
    let mut queries: Vec<_> = probes
        .iter()
        .map(|p| Query {
            about: vec![p.about.clone()],
            entity_boost: true,
            now,
            ..Query::default()
        })
        .collect();
    let entity_p95 = measure("exact entity, compact", &queries, |q| store.recall(q));
    for q in &mut queries {
        q.expand_top = DEFAULT_EXPAND_TOP;
    }
    measure("exact entity, expanded", &queries, |q| store.recall(q));
    for (q, p) in queries.iter_mut().zip(&probes) {
        q.text.clone_from(&p.words);
        q.expand_top = 0;
    }
    measure("text and exact entity, compact", &queries, |q| {
        store.recall(q)
    });

    let scopes: BTreeSet<_> = probes.iter().map(|p| p.scope.clone()).collect();
    let browse: Vec<_> = scopes
        .into_iter()
        .map(|scope| Query {
            scopes: vec![scope],
            now,
            ..Query::default()
        })
        .collect();
    measure("scope only, compact", &browse, |q| store.recall(q));

    // Mirror bench-daemon.py --browse with a fixed clock. Ranking ties can
    // shift between live daemon calls as the recency multiplier decays.
    let global = Query {
        entity_boost: true,
        expand_top: DEFAULT_EXPAND_TOP,
        now,
        ..Query::default()
    };
    let mut reads = Vec::new();
    for timeline in [false, true] {
        for text in ["", "build fails"] {
            reads.push(Query {
                timeline,
                text: text.into(),
                ..global.clone()
            });
        }
    }
    for project in &browse {
        for context in [Default::default(), [("os".into(), "linux".into())].into()] {
            reads.push(Query {
                scopes: project.scopes.clone(),
                context,
                timeline: true,
                ..global.clone()
            });
        }
    }
    measure("ranked and timeline browse", &reads, |q| store.recall(q));

    let ids: Vec<_> = probes.iter().map(|p| (p.id.to_string(), p.id)).collect();
    let prefix_p95 = measure("resolve 24-hex prefix", &ids, |(full, expected)| {
        let id = store
            .resolve(&full[..ClaimId::PREFIX.len() + 1 + 24])
            .unwrap();
        assert_eq!(id, *expected);
        id
    });
    measure("resolve full ID", &ids, |(full, expected)| {
        let id = store.resolve(full).unwrap();
        assert_eq!(id, *expected);
        id
    });
    measure("show by prefix", &ids, |(full, _)| {
        let id = store
            .resolve(&full[..ClaimId::PREFIX.len() + 1 + 24])
            .unwrap();
        store.get(&id, None).unwrap()
    });

    if check {
        for (label, p95) in [("exact entity", entity_p95), ("ID prefix", prefix_p95)] {
            assert!(
                p95 <= Duration::from_micros(500),
                "{label} p95 {p95:?} exceeds 500 µs"
            );
        }
    }
}
