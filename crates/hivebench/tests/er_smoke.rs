use hivebench::baselines::{self, Condition};
use hivebench::run_er;
use hivebench::scenario::load_scenario;
use tempfile::TempDir;

#[test]
fn stale_rate_counts_each_current_result_once_across_conditions() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("timeline.yaml"), "[]").unwrap();
    std::fs::write(
        dir.path().join("memories.gold.yaml"),
        r#"
- {id: new, kind: fact, scope: global, statement: "Parser counts bytes"}
- {id: old, kind: fact, scope: global, statement: "Parser counts characters", status: superseded}
"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("probes.yaml"),
        r#"
- {id: now, query: parser, expect: {claim_ids: [new]}}
- {id: history, query: parser, include_history: true, expect: {claim_ids: [old, new]}}
"#,
    )
    .unwrap();
    let mut scenario = load_scenario(dir.path()).unwrap();
    for condition in [Condition::Hivemind, Condition::B2] {
        let m = run_er(&scenario, condition, 8).unwrap();
        assert_eq!((m.ranked, m.current_ranked, m.stale_hits), (4, 2, 1));
        assert_eq!(m.stale_hit_rate(), 0.5);
        assert_eq!(m.hits_at_k, 3);
    }
    scenario.probes[1].k = Some(1);
    for condition in [Condition::B1b, Condition::B1c, Condition::Oracle] {
        let m = run_er(&scenario, condition, 8).unwrap();
        assert_eq!((m.ranked, m.current_ranked, m.stale_hits), (2, 1, 0));
    }

    // The stale result is still ranked when it's a distractor and the
    // probe expects abstention. Neither property should hide it.
    scenario.distractors.push(scenario.gold.pop().unwrap());
    scenario.probes.truncate(1);
    scenario.probes[0].expect.claim_ids.clear();
    scenario.probes[0].expect.abstain = true;
    let m = run_er(&scenario, Condition::Hivemind, 8).unwrap();
    assert_eq!((m.ranked, m.current_ranked, m.stale_hits), (2, 2, 1));
    assert_eq!((m.abstain_total, m.abstain_correct), (1, 0));
}

#[test]
fn scenario_01_hivemind_hits_gold() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../scenarios/01-recurring-ci-failure");
    let s = load_scenario(&root).expect("load");
    let tmp = TempDir::new().unwrap();
    let store = baselines::open_store(tmp.path()).unwrap();
    let map = baselines::ingest_given(&store, &s, true).unwrap();
    eprintln!("gold_map={map:?}");
    assert!(!map.is_empty(), "ingest should map gold ids");
    let probe = &s.probes[0];
    let q = baselines::probe_query(&probe.query, &probe.ctx, false, false, 8);
    let recall = store.recall(&q);
    eprintln!("query={:?} cards={}", probe.query, recall.cards.len());
    for c in &recall.cards {
        eprintln!(
            "  id={} stmt={}",
            c.id,
            c.statement.chars().take(60).collect::<String>()
        );
    }
    let claim_to_gold: std::collections::BTreeMap<_, _> =
        map.into_iter().map(|(g, c)| (c, g)).collect();
    let mut hits = 0;
    for c in &recall.cards {
        if let Some(g) = claim_to_gold.get(&c.id.to_string()) {
            eprintln!("matched gold {g}");
            if probe.expect.claim_ids.contains(g) {
                hits += 1;
            }
        } else {
            eprintln!("no map for {}", c.id);
        }
    }
    eprintln!("direct hits={hits}");
    let m = run_er(&s, Condition::Hivemind, 8).unwrap();
    eprintln!(
        "metrics hits={} expected={} abstain_total={}",
        m.hits_at_k, m.expected_hits, m.abstain_total
    );
    assert!(m.hits_at_k > 0, "expected at least one hit, got {m:?}");
}

#[test]
fn all_seed_scenarios_run_against_current_engine_contract() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scenarios");
    let scenarios = hivebench::scenario::load_scenarios(root).unwrap();
    assert_eq!(scenarios.len(), 12);
    for scenario in scenarios {
        hivebench::scenario::validate_scenario(&scenario).unwrap();
        let metrics = run_er(&scenario, Condition::Hivemind, 8)
            .unwrap_or_else(|error| panic!("{}: {error:#}", scenario.meta.id));
        assert_eq!(metrics.probes, scenario.probes.len());
    }
}
