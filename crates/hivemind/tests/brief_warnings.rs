//! The prompt hook gets Markdown only, without the card's structured flags.

use std::path::Path;
use std::process::Command;

use hivemind_engine::recall::estimate_tokens;

fn run(dir: &Path, args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_hivemind"))
        .arg("--dir")
        .arg(dir)
        .args(["--as", "brief-test", "--no-fsync"])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn hook(dir: &Path, options: &[&str]) -> String {
    let mut args = vec!["brief", "--hook-json", "--scope", "project:demo", "queue"];
    args.extend_from_slice(options);
    let stdout = run(dir, &args);
    if stdout.is_empty() {
        return String::new();
    }
    let value: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    value["additionalContext"].as_str().unwrap().to_owned()
}

#[test]
fn hook_distinguishes_an_overdue_handoff_from_an_unknown_branch() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    run(
        dir,
        &[
            "remember",
            "Queue migration",
            "--scope",
            "project:demo",
            "--kind",
            "handoff",
            "--when",
            "branch=release",
            "--review-by",
            "2020-01-01",
            "--field",
            "goal=migrate",
            "--field",
            "done=copy",
            "--field",
            "remaining=compare",
            "--field",
            "next_step=check counts",
        ],
    );
    let unknown = hook(dir, &[]);
    assert!(unknown.contains("applicability unknown (branch)"));
    assert!(unknown.contains("review overdue"));
    assert!(unknown.contains("next_step=check counts"));

    let matched = hook(dir, &["--ctx", "branch=release"]);
    assert!(!matched.contains("applicability unknown"));
    assert!(matched.contains("review overdue"));
    assert!(hook(dir, &["--ctx", "branch=main"]).is_empty());
}

#[test]
fn compact_hook_keeps_warnings_inside_the_token_budget() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let statement = format!("Queue metrics {} end", "λ".repeat(900));
    run(
        dir,
        &[
            "remember",
            &statement,
            "--scope",
            "project:demo",
            "--when",
            "branch=release",
            "--when",
            "os=linux",
            "--when",
            "tier=staging",
        ],
    );
    let compact = hook(dir, &["--budget", "160"]);
    assert!(compact.contains("applicability unknown (branch, os +1)"));
    assert!(compact.contains("truncated"));
    assert!(!compact.contains("review overdue"));
    let cost = estimate_tokens(&compact);
    assert!(cost <= 160);
    assert!(hook(dir, &["--budget", &(cost - 1).to_string()]).is_empty());

    let full = hook(dir, &[]);
    assert!(full.contains(&statement));
    assert!(!full.contains("truncated"));
}
