//! Run the same CLI workloads with a direct store and a live daemon.

use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use hivemind::client::Client;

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
