//! Run the same CLI workloads with a direct store and a live daemon.

use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use hivemind::client::Client;
use serde_json::Value;

fn invoke(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_hivemind"))
        .env_clear()
        .current_dir(dir)
        .arg("--dir")
        .arg(dir)
        .args(["--as", "worker", "--no-fsync"])
        .args(args)
        .output()
        .unwrap()
}

fn run(dir: &Path, args: &[&str]) -> String {
    let output = invoke(dir, args);
    assert!(output.status.success(), "{args:?} failed: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn(dir: &Path) -> Daemon {
    let mut daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_hivemindd"))
            .env_clear()
            .env("RUST_LOG", "warn")
            .current_dir(dir)
            .arg("--dir")
            .arg(dir)
            .args(["--no-fsync", "--idle-timeout", "30"])
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while Client::connect(dir).is_err() {
        assert!(daemon.0.try_wait().unwrap().is_none(), "daemon exited");
        assert!(Instant::now() < deadline, "daemon startup timed out");
        std::thread::sleep(Duration::from_millis(25));
    }
    daemon
}

#[test]
fn recall_preserves_text_and_json_with_a_running_daemon() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    run(
        dir,
        &[
            "remember",
            "Build instructions",
            "--kind",
            "solution",
            "--scope",
            "project:app",
            "--when",
            "os=linux",
            "--quote",
            "error",
            "--field",
            "fix=update",
        ],
    );
    run(
        dir,
        &[
            "remember",
            "External note",
            "--scope",
            "project:app",
            "--origin",
            "external",
        ],
    );

    let cases: [&[&str]; 6] = [
        &["recall", "--latest", "--ctx", "os=linux"],
        &["recall", "--latest", "--ctx", "os=macos", "--all-contexts"],
        &["recall", "--latest", "--expand-top", "0"],
        &["recall", "--latest", "--limit", "1"],
        &["recall", "--scope", "project:empty"],
        &["recall", "build"],
    ];
    let direct = cases.map(|args| run(dir, args));
    assert!(direct[0].contains("QUARANTINED"));
    assert!(direct[0].contains("applies:match"));
    assert!(direct[0].contains("fields: fix=update\nquotes: error"));
    assert!(direct[0].contains("2 of 2 shown (0 omitted)"));
    assert!(direct[1].contains("inapplicable here"));
    assert!(direct[2].contains("applicability unknown"));
    assert!(direct[3].contains("1 of 2 shown (1 omitted)"));
    assert_eq!(direct[4], "no matching memories\n");
    assert!(direct[5].contains("Build instructions"));

    let mut daemon = spawn(dir);
    for (args, expected) in cases.into_iter().zip(direct) {
        assert_eq!(run(dir, args), expected, "{args:?}");
    }

    let json: serde_json::Value = serde_json::from_str(&run(
        dir,
        &["recall", "--json", "--latest", "--ctx", "os=linux"],
    ))
    .unwrap();
    assert_eq!(json["ranking"], "recorded-at-desc");
    assert!(json["store_id"].is_string());
    assert_eq!(json["as_of_offset"], 2);
    assert_eq!(json["cards"][0]["presentation"], "quarantined");
    assert_eq!(json["cards"][1]["payload"]["fix"], "update");
    assert!(json["cards"][1].get("flags").is_none());
    assert!(daemon.0.try_wait().unwrap().is_none());
}

#[test]
fn feedback_retry_keeps_the_original_offset_and_counts_once() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let write: Value = serde_json::from_str(&run(
        dir,
        &[
            "remember",
            "Parse tabular reports",
            "--scope",
            "project:app",
            "--json",
        ],
    ))
    .unwrap();
    let id = write["claim"].as_str().unwrap();
    let args = ["feedback", id, "helpful", "--idempotency-key", "report-1"];
    assert_eq!(run(dir, &args), "recorded feedback (offset 1)\n");
    let retry = run(dir, &args);
    assert_eq!(retry, "already recorded feedback (offset 1)\n");

    let _daemon = spawn(dir);
    assert_eq!(run(dir, &args), retry);
    let receipt: Value =
        serde_json::from_str(&run(dir, &[&args[..], &["--json"]].concat())).unwrap();
    assert_eq!(receipt["replayed"], true);
    assert_eq!(receipt["offset"], 1);
    let detail: Value = serde_json::from_str(&run(dir, &["show", id, "--json"])).unwrap();
    assert_eq!(detail["feedback"]["helpful"], 1);
}

#[test]
fn forget_retries_return_the_tombstone_even_after_later_writes_and_reopen() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let json = |args: &[&str]| -> Value {
        serde_json::from_str(&run(dir, &[&["--json"][..], args].concat())).unwrap()
    };
    let claim = json(&["remember", "Obsolete report", "--scope", "project:app"]);
    let id = claim["claim"].as_str().unwrap();
    let forget = [
        "forget",
        id,
        "--reason",
        "expired",
        "--idempotency-key",
        "erase-report",
    ];
    let first = json(&forget);
    assert_eq!(first["replayed"], false);
    let later = json(&["remember", "Current report", "--scope", "project:app"]);
    assert!(later["offset"].as_u64().unwrap() > first["offset"].as_u64().unwrap());

    let check_retry = || {
        let retry = json(&forget);
        assert_eq!(retry["replayed"], true);
        assert_eq!(retry["claim"], id);
        assert_eq!(retry["offset"], first["offset"]);
        assert_eq!(retry["event"], first["event"]);
        assert_eq!(json(&["stats"])["events"], 3);
    };
    check_retry();
    let _daemon = spawn(dir);
    check_retry();
}

#[test]
fn remember_shows_only_same_scope_matches_with_their_quarantine_label() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let statement = "The report parser accepts tab separated values";
    let seed = |scope| {
        let receipt: Value = serde_json::from_str(&run(
            dir,
            &[
                "remember", statement, "--scope", scope, "--origin", "external", "--json",
            ],
        ))
        .unwrap();
        receipt["claim"].as_str().unwrap().to_owned()
    };
    let other = seed("project:other");
    let same = seed("project:app");

    let _daemon = spawn(dir);
    let text = run(dir, &["remember", statement, "--scope", "project:app"]);
    assert!(text.contains(&same), "{text}");
    assert!(!text.contains(&other), "{text}");
    assert!(text.contains("QUARANTINED"), "{text}");
}

#[test]
fn a_worker_can_retry_after_release_and_brief_only_new_decisions() {
    for use_daemon in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let _daemon = use_daemon.then(|| spawn(dir));
        let read = |args: &[&str]| -> Value {
            serde_json::from_str(&run(dir, &[&["--json"][..], args].concat())).unwrap()
        };
        let fails = |args: &[&str], why: &str| {
            let out = invoke(dir, args);
            assert!(!out.status.success(), "{args:?} unexpectedly succeeded");
            assert!(
                String::from_utf8_lossy(&out.stderr).contains(why),
                "{args:?}: {out:?}"
            );
        };

        run(
            dir,
            &[
                "remember",
                "Earlier decision",
                "--kind",
                "decision",
                "--scope",
                "project:demo",
            ],
        );
        let lease = read(&["lease", "acquire", "demo:parser"]);
        let token = lease["lease"]["token"].as_u64().unwrap().to_string();
        let before = read(&["brief", "--scope", "project:demo"]);
        let id = before["store_id"].as_str().unwrap();
        let from = before["as_of_offset"].as_u64().unwrap().to_string();
        let guarded = [
            "remember",
            "Scan comments before parsing",
            "--kind",
            "decision",
            "--scope",
            "project:demo",
            "--lease",
            "demo:parser",
        ];
        let leased = [&guarded[..], &["--lease-token", &token]].concat();
        let write = [
            &leased[..],
            &[
                "--if-absent-about",
                "parser:comments",
                "--idempotency-key",
                "decision-1",
            ],
        ]
        .concat();
        let receipt = read(&write);
        assert_eq!(receipt["offset"], before["as_of_offset"]);
        run(dir, &["lease", "release", "demo:parser", &token]);
        let retry = read(&write);
        assert_eq!(retry["replayed"], true);
        assert_eq!(retry["claim"], receipt["claim"]);
        fails(&leased, "released");
        fails(&guarded, "--lease-token");
        run(dir, &["remember", "New fact", "--scope", "project:demo"]);
        run(
            dir,
            &[
                "remember",
                "New external decision",
                "--scope",
                "project:demo",
                "--kind",
                "decision",
                "--origin",
                "external",
            ],
        );
        let summary = ["brief", "--scope", "project:demo", "--kind", "decision"];
        let delta = [&summary[..], &["--store-id", id, "--since-offset", &from]].concat();
        let brief = read(&delta);
        assert_eq!(brief["matched"], 1);
        assert_eq!(brief["cards"][0]["id"], receipt["claim"]);
        assert_eq!(brief["as_of_offset"], 6);
        let head = brief["as_of_offset"].to_string();
        // A non-matching prompt triggers the small-project fallback, which
        // must respect the exact same cursor and kind filters.
        let fallback = [
            &summary[..],
            &["--store-id", id, "--since-offset", &head, "zzzzzz"],
        ]
        .concat();
        assert_eq!(read(&fallback)["rendered"], "");
        fails(
            &["brief", "--store-id", id, "--since-offset", "100"],
            "ahead",
        );
        fails(
            &[
                "brief",
                "--store-id",
                "different-store",
                "--since-offset",
                "0",
            ],
            "different store",
        );
        fails(&["brief", "--store-id", id], "--since-offset");
    }
}

#[test]
fn lease_text_uses_the_expiry_from_json_with_or_without_a_daemon() {
    for use_daemon in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let _daemon = use_daemon.then(|| spawn(dir));
        let show = || {
            let raw = run(dir, &["--json", "lease", "show", "demo:parser"]);
            let lease: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(lease["holder"], "worker");
            assert_eq!(lease["token"], 1);
            hivemind_core::Timestamp::from_millis(lease["expires_at"].as_i64().unwrap())
        };

        assert_eq!(run(dir, &["lease", "show"]), "(no leases)\n");
        let acquired = run(dir, &["lease", "acquire", "demo:parser"]);
        assert_eq!(
            acquired,
            format!("acquired demo:parser token 1 expires {}\n", show())
        );
        let renewed = run(
            dir,
            &["lease", "renew", "demo:parser", "1", "--ttl-secs", "600"],
        );
        let expiry = show();
        assert_eq!(
            renewed,
            format!("renewed demo:parser token 1 expires {expiry}\n")
        );
        let active = format!("demo:parser token 1 holder worker expires {expiry} active=true\n");
        assert_eq!(run(dir, &["lease", "show", "demo:parser"]), active);
        assert_eq!(run(dir, &["lease", "show"]), active);
        assert_eq!(
            run(dir, &["lease", "release", "demo:parser", "1"]),
            "released demo:parser token 1\n"
        );
        let list: Value = serde_json::from_str(&run(dir, &["--json", "lease", "show"])).unwrap();
        assert_eq!(list[0]["released"], true);
        assert_eq!(list[0]["active"], false);
        assert_eq!(
            run(dir, &["lease", "show"]),
            active.replace("active=true", "active=false")
        );
    }
}
