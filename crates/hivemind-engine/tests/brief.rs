//! Prompt size, scope and eligibility rules for automatic briefings.

use hivemind_core::{Actor, ClaimData, ClaimKind, EvidenceRef, Origin, RetractReason, Scope};
use hivemind_engine::{
    BriefRequest, Durability, Options, Remember, Store, recall::estimate_tokens,
};

fn setup() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(
        dir.path(),
        Options {
            durability: Durability::NoFsync,
            ..Options::default()
        },
    )
    .unwrap();
    (dir, store)
}

#[test]
fn complete_rendering_stays_within_budget_and_falls_back_to_compact_cards() {
    let (_dir, store) = setup();
    let actor = Actor::agent("reader");
    let scope: Scope = "project:lims".parse().unwrap();
    let mut claim = ClaimData::new(
        ClaimKind::Fact,
        format!("Aurora timing {}", "π".repeat(900)),
        scope.clone(),
    );
    claim
        .provenance
        .citations
        .push("src/scheduler.rs:18".parse().unwrap());
    claim
        .payload
        .insert("inputs".into(), "λ".repeat(2048).into());
    let id = store
        .remember(&actor, Remember::new(claim))
        .unwrap()
        .claim
        .unwrap();
    let req = BriefRequest {
        text: "aurora".into(),
        scopes: vec![scope],
        ..BriefRequest::default()
    };
    for budget in [0, 1, 45, 95, 150, 360, 1200] {
        let brief = store.brief(&BriefRequest {
            budget_tokens: Some(budget),
            ..req.clone()
        });
        assert_eq!(brief.estimated_tokens, estimate_tokens(&brief.rendered));
        assert!(
            brief.estimated_tokens <= budget,
            "{budget}: {:?}",
            brief.estimated_tokens
        );
        assert_eq!(brief.matched, 1);
        if budget <= 45 {
            assert!(brief.rendered.is_empty());
            assert_eq!(brief.omitted, 1);
        } else if budget >= 150 {
            let card = &brief.cards[0];
            assert_eq!(card.id, id);
            assert_eq!(card.statement.contains('…'), budget == 150);
            assert_eq!(
                brief.rendered.contains("src/scheduler.rs:18"),
                budget >= 360
            );
            assert_eq!(brief.rendered.contains("inputs="), budget == 1200);
        }
    }
    assert!(
        store
            .brief(&BriefRequest {
                limit: Some(0),
                ..req
            })
            .rendered
            .is_empty()
    );
}

#[test]
fn fallback_counts_all_eligible_matches_across_requested_projects() {
    let (_dir, store) = setup();
    let actor = Actor::agent("writer");
    let a: Scope = format!("project:{}", "a".repeat(190)).parse().unwrap();
    let b: Scope = format!("project:{}", "b".repeat(190)).parse().unwrap();
    let req = BriefRequest {
        text: "qxzv".into(),
        scopes: vec![a.clone(), b.clone(), a.clone(), Scope::Global],
        context: [("os".into(), "linux".into())].into_iter().collect(),
        limit: Some(10),
        budget_tokens: Some(4096),
        ..BriefRequest::default()
    };
    for i in 0..8 {
        let scope = if i % 2 == 0 { a.clone() } else { b.clone() };
        let claim = ClaimData::new(
            ClaimKind::Fact,
            format!("procedure {i} {}", "work ".repeat(65)),
            scope,
        );
        store.remember(&actor, Remember::new(claim)).unwrap();
    }
    for _ in 0..15 {
        let mut claim = ClaimData::new(ClaimKind::Fact, "outside evidence", a.clone());
        claim.provenance.origin = Origin::External;
        store.remember(&actor, Remember::new(claim)).unwrap();
    }
    let mut claim = ClaimData::new(ClaimKind::Fact, "mac only", b.clone());
    claim.applies_when.insert("os".into(), "macos".into());
    store.remember(&actor, Remember::new(claim)).unwrap();
    let id = store
        .remember(
            &actor,
            Remember::new(ClaimData::new(ClaimKind::Fact, "obsolete", a.clone())),
        )
        .unwrap()
        .claim
        .unwrap();
    store
        .retract(&actor, id, RetractReason::Wrong, "", None, None)
        .unwrap();
    store
        .remember(
            &actor,
            Remember::new(ClaimData::new(
                ClaimKind::Fact,
                "global advice",
                Scope::Global,
            )),
        )
        .unwrap();

    let small = store.brief(&req);
    assert_eq!(small.matched, 8);
    assert_eq!(small.cards.len(), 8);
    assert!(
        small
            .cards
            .iter()
            .all(|card| card.statement.starts_with("procedure"))
    );
    store
        .remember(
            &actor,
            Remember::new(ClaimData::new(
                ClaimKind::Fact,
                "ninth current observation",
                b,
            )),
        )
        .unwrap();
    let large = store.brief(&BriefRequest {
        limit: Some(1),
        budget_tokens: Some(205),
        ..req
    });
    assert!(large.rendered.is_empty());
    assert_eq!(large.matched, 0);
}

#[test]
fn hydrates_only_fitting_repo_snapshots() {
    let (dir, store) = setup();
    let actor = Actor::agent("writer");
    let mut claim = ClaimData::new(ClaimKind::Fact, "Aurora build inputs", Scope::Global);
    for (name, data, origin) in [
        ("build.log", "Build output".to_owned(), Origin::ToolOutput),
        ("long.md", "x".repeat(2400), Origin::RepoFile),
        (
            "tiny.md",
            "small specification".to_owned(),
            Origin::RepoFile,
        ),
    ] {
        let (hash, _) = store
            .put_artifact(&actor, data.as_bytes(), None, Some(name.into()), origin)
            .unwrap();
        claim.provenance.evidence.push(EvidenceRef::Artifact(hash));
    }
    store.remember(&actor, Remember::new(claim)).unwrap();
    let brief = store.brief(&BriefRequest {
        text: "Aurora".into(),
        workspace: Some(dir.path().into()),
        budget_tokens: Some(115),
        ..BriefRequest::default()
    });
    assert!(brief.estimated_tokens <= 115);
    assert_eq!(
        brief.cards[0].snapshots,
        [("tiny.md".into(), "small specification".into())]
    );
}

#[test]
fn untrusted_lexical_hits_cannot_crowd_out_an_eligible_match() {
    let (_dir, store) = setup();
    let actor = Actor::agent("writer");
    let text = "quartz papaya willow";
    for i in 0..100 {
        let mut claim = ClaimData::new(ClaimKind::Fact, format!("{text} note {i}"), Scope::Global);
        claim.provenance.origin = Origin::External;
        store.remember(&actor, Remember::new(claim)).unwrap();
    }
    let receipt = store
        .remember(
            &actor,
            Remember::new(ClaimData::new(
                ClaimKind::Fact,
                "quartz dependency",
                Scope::Global,
            )),
        )
        .unwrap();
    let brief = store.brief(&BriefRequest {
        text: text.into(),
        scopes: vec![Scope::Global],
        limit: Some(1),
        ..BriefRequest::default()
    });
    assert_eq!(
        brief.cards.iter().map(|card| card.id).collect::<Vec<_>>(),
        [receipt.claim.unwrap()]
    );
}
