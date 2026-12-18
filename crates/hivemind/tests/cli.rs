//! End-to-end CLI behavior.

use std::path::Path;
use std::process::Command;

fn hivemind(dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_hivemind"));
    cmd.arg("--dir")
        .arg(dir)
        .arg("--as")
        .arg("cli-test")
        .arg("--no-fsync");
    cmd
}

fn run(cmd: &mut Command) -> String {
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn json(cmd: &mut Command) -> serde_json::Value {
    serde_json::from_str(&run(cmd.arg("--json"))).unwrap()
}

#[test]
fn remember_recall_show_and_supersede() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let log = dir.join("build.log");
    std::fs::write(
        &log,
        "ld: symbol(s) not found for architecture arm64\n  _SSL_CTX_new",
    )
    .unwrap();

    let first = json(hivemind(dir).args([
        "remember",
        "Linking fails with _SSL_CTX_new not found on macOS arm64; set OPENSSL_DIR to brew openssl@3",
        "--kind", "solution",
        "--scope", "project:acme/api",
        "--about", "pkg:cargo/openssl-sys",
        "--when", "os=macos",
        "--when", "dep:cargo/openssl-sys=>=0.9.100, <0.10",
        "--field", "fix=export OPENSSL_DIR=$(brew --prefix openssl@3)",
        "--cite", ".cargo/config.toml:3-5@4b2c9e1",
        "--evidence-file",
    ]).arg(&log));
    let id = first["claim"].as_str().unwrap().to_owned();

    let hits = json(hivemind(dir).args([
        "recall",
        "_SSL_CTX_new",
        "not",
        "found",
        "--ctx",
        "os=macos",
        "--ctx",
        "dep:cargo/openssl-sys=0.9.103",
    ]));
    assert_eq!(hits["cards"][0]["id"], id.as_str());
    assert_eq!(hits["cards"][0]["applicability"]["state"], "match");

    let none = json(hivemind(dir).args(["recall", "_SSL_CTX_new", "--ctx", "os=linux"]));
    assert_eq!(none["cards"].as_array().unwrap().len(), 0);

    let prefix = &id["clm_".len()..id.len() - 8];
    let detail = run(hivemind(dir).args(["show", prefix, "--evidence"]));
    assert!(detail.contains("OPENSSL_DIR"));
    assert!(detail.contains("| ld: symbol(s) not found"));

    let second = json(hivemind(dir).args([
        "remember",
        "Linking fails with _SSL_CTX_new on macOS arm64; install openssl@3 with Homebrew and set OPENSSL_DIR",
        "--kind", "solution",
        "--scope", "project:acme/api",
        "--supersedes", prefix,
    ]));
    let current = json(hivemind(dir).args(["recall", "_SSL_CTX_new"]));
    assert_eq!(current["cards"].as_array().unwrap().len(), 1);
    assert_eq!(current["cards"][0]["id"], second["claim"]);

    let history = json(hivemind(dir).args(["recall", "_SSL_CTX_new", "--history"]));
    assert_eq!(history["cards"].as_array().unwrap().len(), 2);
    let timeline =
        json(hivemind(dir).args(["recall", "_SSL_CTX_new", "--timeline", "--since", "1h"]));
    assert_eq!(timeline["cards"][0]["id"], id.as_str());
    assert_eq!(timeline["cards"][1]["id"], second["claim"]);
    let latest = json(hivemind(dir).args(["recall", "--latest", "--since", "1h"]));
    assert_eq!(latest["ranking"], "recorded-at-desc");
    assert_eq!(latest["matched"], 1);
    assert_eq!(latest["cards"][0]["id"], second["claim"]);
    let recent = json(hivemind(dir).args(["recall", "--latest", "--history", "--limit", "1"]));
    assert_eq!(recent["omitted"], 1);
    assert_eq!(recent["cards"][0]["id"], second["claim"]);
    let early = json(hivemind(dir).args(["recall", "--timeline", "--before", "1970-01-02"]));
    assert_eq!(early["matched"], 0);

    let text = run(hivemind(dir).args(["recall", "_SSL_CTX_new"]));
    assert!(text.contains("| solution | active |"));
    assert!(text.contains("1 of 1 shown"));

    let stats = json(hivemind(dir).arg("stats"));
    assert_eq!(stats["claims"], 2);
    assert_eq!(stats["by_status"]["superseded"], 1);
    run(hivemind(dir).arg("verify"));
}

#[test]
fn conditional_create_attaches_a_subject_and_existing_evidence() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let file = dir.join("spec.txt");
    std::fs::write(&file, "The deployment port is 3000.").unwrap();
    let hash = json(hivemind(dir).arg("put").arg(&file))["hash"]
        .as_str()
        .unwrap()
        .to_owned();
    let args = [
        "remember",
        "Use port 3000.",
        "--scope",
        "project:deploy",
        "--if-absent-about",
        "config:port",
        "--evidence-artifact",
        &hash,
    ];
    let first = json(hivemind(dir).args(args));
    let id = first["claim"].as_str().unwrap();
    let detail = json(hivemind(dir).args(["show", id]));
    assert_eq!(detail["about"], serde_json::json!(["config:port"]));
    assert_eq!(detail["provenance"]["evidence"][0]["artifact"], hash);

    let conflict = hivemind(dir).args(args).output().unwrap();
    assert!(!conflict.status.success());
    assert!(String::from_utf8_lossy(&conflict.stderr).contains(id));
    let rejected = hivemind(dir)
        .args(args)
        .arg("--evidence-file")
        .arg(&file)
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    assert_eq!(json(hivemind(dir).arg("stats"))["events"], 2);
}

#[test]
fn rejects_secrets_and_bad_input_with_clear_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let output = hivemind(tmp.path())
        .args([
            "remember",
            "use token ghp_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa for the API",
            "--scope",
            "project:x",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("likely secret"));

    let output = hivemind(tmp.path())
        .args(["remember", "x", "--scope", "planet:mars"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("invalid scope"));

    let output = hivemind(tmp.path())
        .args([
            "remember",
            "Cache warmup takes 5 minutes",
            "--scope",
            "project:a",
            "--review-by",
            "9000y",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success(), "far-future times are rejected");
}

#[test]
fn prerelease_toolchains_still_match() {
    let tmp = tempfile::tempdir().unwrap();
    run(hivemind(tmp.path()).args([
        "remember",
        "rustdoc --check-cfg needs rust 1.65 or newer",
        "--scope",
        "project:a",
        "--when",
        "toolchain:rust=>=1.65",
    ]));
    let hits = json(hivemind(tmp.path()).args([
        "recall",
        "check-cfg",
        "--ctx",
        "toolchain:rust=1.80.0-nightly",
    ]));
    assert_eq!(hits["cards"].as_array().unwrap().len(), 1);
    assert_eq!(hits["cards"][0]["applicability"]["state"], "match");
}

#[test]
fn forget_removes_claim_from_recall() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let remembered = json(hivemind(dir).args([
        "remember",
        "secret preference: favorite color is chartreuse-neptune",
        "--scope",
        "project:acme/api",
    ]));
    let id = remembered["claim"].as_str().unwrap();
    let before = json(hivemind(dir).args(["recall", "chartreuse-neptune"]));
    assert_eq!(before["cards"].as_array().unwrap().len(), 1);

    let forgotten = json(hivemind(dir).args(["forget", id, "--reason", "user deletion request"]));
    assert_eq!(forgotten["claim"], id);

    let after = json(hivemind(dir).args(["recall", "chartreuse-neptune", "--history"]));
    assert_eq!(after["cards"].as_array().unwrap().len(), 0);

    let show = hivemind(dir).args(["show", id]).output().unwrap();
    assert!(!show.status.success());
}

#[test]
fn torn_writes_are_reported_on_open() {
    let tmp = tempfile::tempdir().unwrap();
    run(hivemind(tmp.path()).args(["remember", "first claim", "--scope", "project:a"]));
    let segment = tmp.path().join("log").join("00000000000000000000.hlog");
    let mut bytes = std::fs::read(&segment).unwrap();
    bytes.extend_from_slice(&[0x5a; 21]);
    std::fs::write(&segment, bytes).unwrap();
    let output = hivemind(tmp.path())
        .args(["recall", "first"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("removed 21 bytes"));
    let stats = json(hivemind(tmp.path()).arg("stats"));
    assert_eq!(stats["recoveries"].as_array().unwrap().len(), 1);
}

#[test]
fn hook_infers_scope_without_payload_cwd_and_budgets_the_injected_text() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("store");
    let workspace = tmp.path().join("editor");
    std::fs::create_dir(&workspace).unwrap();
    for (scope, text) in [
        ("project:editor", "Aurora editor convention"),
        ("project:unrelated", "Aurora unrelated convention"),
    ] {
        run(hivemind(&dir).args(["remember", text, "--scope", scope]));
    }
    let expected = json(hivemind(&dir).args([
        "brief",
        "aurora",
        "--scope",
        "project:editor",
        "--scope",
        "global",
    ]));
    let budget = expected["estimated_tokens"].as_u64().unwrap().to_string();
    let output = run(hivemind(&dir).current_dir(&workspace).args([
        "brief",
        "--hook-json",
        "--budget",
        &budget,
        "aurora",
    ]));
    let hook: serde_json::Value = serde_json::from_str(&output).unwrap();
    let text = hook["additionalContext"].as_str().unwrap();
    assert_eq!(text, expected["rendered"].as_str().unwrap());
    assert!(text.contains("Aurora editor convention"));
    assert!(!text.contains("unrelated"));
    assert!(
        run(hivemind(&dir).current_dir(&workspace).args([
            "brief",
            "--hook-json",
            "--budget",
            "1",
            "aurora",
        ]))
        .is_empty()
    );
}

#[test]
fn catch_up_pages_through_one_claim_and_resumes_at_the_scanned_end() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let remember = |text: &str| {
        json(hivemind(dir).args([
            "remember",
            text,
            "--scope",
            "project:demo",
            "--kind",
            "decision",
        ]))
    };
    let claim = remember("Track this decision");
    let id = claim["claim"].as_str().unwrap();
    remember("Another decision");
    run(hivemind(dir).args(["invalidate", id, "--reason", "Changed plan"]));
    remember("Unrelated tail");

    let catch_up = || {
        let mut cmd = hivemind(dir);
        cmd.env("HIVEMIND_IDLE_TIMEOUT", "5").args([
            "watch",
            "--catch-up",
            "--claim",
            id,
            "--limit",
            "1",
            "--json",
        ]);
        cmd
    };
    let pages: Vec<serde_json::Value> = run(&mut catch_up())
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(pages.len(), 3);
    assert_eq!(pages[0]["events"][0]["offset"], 0);
    assert_eq!(pages[0]["next_offset"], 1);
    assert_eq!(pages[1]["events"][0]["offset"], 2);
    assert_eq!(pages[1]["next_offset"], 3);
    assert_eq!(pages[2]["events"], serde_json::json!([]));
    assert_eq!(pages[2]["next_offset"], 4);
    let store_id = pages[2]["store_id"].as_str().unwrap();
    let idle = run(catch_up().args(["--from", "4", "--store-id", store_id]));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&idle).unwrap(),
        pages[2]
    );
    assert!(!catch_up().arg("--once").output().unwrap().status.success());
    assert!(
        !catch_up()
            .args(["--from", "5"])
            .output()
            .unwrap()
            .status
            .success()
    );
    hivemind::client::Client::connect(dir)
        .unwrap()
        .call("shutdown", serde_json::json!({}))
        .unwrap();
}

#[test]
fn watch_starts_a_shared_daemon_and_resumes_from_the_scanned_cursor() {
    use std::io::BufRead;
    use std::process::Stdio;

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    run(hivemind(dir).args([
        "remember",
        "prior decision",
        "--kind",
        "decision",
        "--scope",
        "project:api",
    ]));
    let mut watcher = hivemind(dir)
        .env("HIVEMIND_IDLE_TIMEOUT", "2")
        .args([
            "watch",
            "--session",
            "watch-reader",
            "--scope",
            "project:api",
            "--kind",
            "decision",
            "--once",
            "--wait-ms",
            "5000",
            "--json",
        ])
        .stderr(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = String::new();
    std::io::BufReader::new(watcher.stderr.as_mut().unwrap())
        .read_line(&mut ready)
        .unwrap();
    assert!(
        ready.starts_with("watching store ") && ready.ends_with(" from offset 1\n"),
        "{ready}"
    );

    run(hivemind(dir).args(["remember", "unrelated event", "--scope", "project:api"]));
    run(hivemind(dir).args([
        "remember",
        "follow-up decision",
        "--origin",
        "external",
        "--kind",
        "decision",
        "--scope",
        "project:api",
    ]));
    let result = watcher.wait_with_output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let page: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(page["events"].as_array().unwrap().len(), 1);
    assert_eq!(page["events"][0]["offset"], 2);
    assert_eq!(page["next_offset"], 3);
    let id = page["store_id"].as_str().unwrap();

    let resume = |from: &str, store: &str| {
        let mut cmd = hivemind(dir);
        cmd.args([
            "watch",
            "--from",
            from,
            "--store-id",
            store,
            "--once",
            "--wait-ms",
            "0",
            "--limit",
            "1",
        ]);
        cmd
    };
    let first = json(&mut resume("0", id));
    assert_eq!(first["next_offset"], 1);
    assert_eq!(first["head_offset"], 3);
    let row: serde_json::Value = serde_json::from_str(&run(&mut resume("1", id))).unwrap();
    assert_eq!(row["event"]["body"]["data"]["statement"], "unrelated event");
    let end = json(&mut resume("3", id));
    assert_eq!(end["events"], serde_json::json!([]));
    assert_eq!(end["next_offset"], 3);
    assert!(
        !resume("1", "other-store")
            .output()
            .unwrap()
            .status
            .success()
    );
    let receipt = json(hivemind(dir).args([
        "--session",
        "watch-reader",
        "remember",
        "recorded after observing",
        "--scope",
        "project:api",
    ]));
    let detail = json(hivemind(dir).args(["show", receipt["claim"].as_str().unwrap()]));
    assert_eq!(detail["tainted"], true);
    hivemind::client::Client::connect(dir)
        .unwrap()
        .call("shutdown", serde_json::json!({}))
        .unwrap();
}

#[test]
fn remote_watch_rejects_insecure_bearer_destinations_before_connecting() {
    let tmp = tempfile::tempdir().unwrap();
    for url in [
        "http://memory.example",
        "https://test-bearer@memory.example",
        "https://memory.example/?access_token=test-bearer",
    ] {
        let output = hivemind(tmp.path())
            .env("HIVEMIND_TOKEN", "test-bearer")
            .args(["watch", "--remote", url, "--once"])
            .output()
            .unwrap();
        assert!(!output.status.success());
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains("--remote"), "{error}");
        assert!(!error.contains("test-bearer"));
    }
}

fn import_stdin(cmd: &mut Command, input: &str) -> std::process::Output {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = cmd
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn import_dry_run_validates_without_opening_a_store() {
    let tmp = tempfile::tempdir().unwrap();
    for (format, input) in [
        ("markdown", "## One choice\n\n## Another choice\n"),
        (
            "jsonl",
            r#"{"scope":"global","fact":"One choice"}

{"scope":"global","fact":"Another choice"}"#,
        ),
    ] {
        let dir = tmp.path().join(format);
        let path = tmp.path().join("input");
        std::fs::write(&path, input).unwrap();
        let args = ["import", "--format", format];
        let report = json(hivemind(&dir).args(args).arg("--dry-run").arg(&path));
        assert_eq!(report, serde_json::json!({"dry_run":true,"would_import":2}));
        assert!(run(hivemind(&dir).args(args).arg("--dry-run").arg(&path)).contains("dry-run: 2 "));
        assert!(!dir.exists());

        let real = import_stdin(hivemind(&dir).args(args).arg("--json"), input);
        assert!(real.status.success(), "{real:?}");
        let written: serde_json::Value = serde_json::from_slice(&real.stdout).unwrap();
        assert_eq!(written["imported"], report["would_import"]);
        assert_eq!(written["claims"].as_array().unwrap().len(), 2);
        assert_eq!(json(hivemind(&dir).arg("stats"))["events"], 2);
    }
}

#[test]
fn import_invalid_later_claim_reports_location_before_any_write() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    json(hivemind(dir).args(["remember", "Existing claim", "--scope", "global"]));
    for (format, input, location, reason) in [
        (
            "markdown",
            "## Good\n\n## Bad\n- **scope:** `invalid`\n",
            "Markdown section at line 3",
            "invalid scope",
        ),
        (
            "markdown",
            "## Good\n##   \n",
            "Markdown section at line 2",
            "statement is empty",
        ),
        (
            "jsonl",
            r#"{"scope":"global","fact":"Good"}

{"scope":"global","fact":"\u200b"}"#,
            "JSONL line 3",
            "statement is empty",
        ),
        (
            "jsonl",
            r#"{"scope":"global","fact":"Good"}
{"scope":"global"}"#,
            "JSONL line 2",
            "missing field `fact`",
        ),
    ] {
        let path = dir.join("input");
        std::fs::write(&path, input).unwrap();
        let args = ["import", "--format", format];
        let dry = import_stdin(hivemind(dir).args(args).arg("--dry-run"), input);
        let real = hivemind(dir).args(args).arg(&path).output().unwrap();
        for result in [dry, real] {
            assert!(!result.status.success());
            let error = String::from_utf8(result.stderr).unwrap();
            assert!(
                error.contains(location) && error.contains(reason),
                "{error}"
            );
        }
        assert_eq!(json(hivemind(dir).arg("stats"))["events"], 1);
    }
}

#[test]
fn import_reports_acknowledged_prefix_on_capacity_error() {
    let tmp = tempfile::tempdir().unwrap();
    let output = import_stdin(
        hivemind(tmp.path())
            .env("HIVEMIND_MAX_CLAIMS", "1")
            .args(["import", "--format", "markdown"]),
        "## First\n## Second\n",
    );
    assert!(!output.status.success());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(
        error.contains("line 2")
            && error.contains("1 already imported")
            && error.contains("capacity"),
        "{error}"
    );
    assert_eq!(json(hivemind(tmp.path()).arg("stats"))["events"], 1);
}
