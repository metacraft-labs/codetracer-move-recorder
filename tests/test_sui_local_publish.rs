//! First publish and upgrade on a real local Sui node.
//!
//! A first publish records `0x0` in the package build and a new address in
//! the trace. An upgrade records a new `version_id`. `--source-dir` must
//! still map steps onto the local source when the rebuilt bytecode matches
//! what `sui replay` wrote.
//!
//! The test uses the local node already listening on GraphQL port 9125 when
//! one is up; otherwise it starts `sui start --force-regenesis --with-faucet
//! --with-graphql`. A missing `sui` or a node that cannot replay fails the
//! test.

mod common;

use std::fs;
use std::net::TcpStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use common::prerequisites::require_sui;

const GRAPHQL: &str = "http://127.0.0.1:9125/graphql";

fn graphql_up() -> bool {
    TcpStream::connect("127.0.0.1:9125").is_ok()
}

fn ensure_local_node() {
    if graphql_up() {
        return;
    }
    let mut path = std::env::var("PATH").unwrap_or_default();
    path = format!("/usr/lib/postgresql/16/bin:{path}");
    let child = Command::new("sui")
        .args([
            "start",
            "--force-regenesis",
            "--with-faucet",
            "--with-graphql",
        ])
        .env("PATH", path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start a local Sui node");
    // The node must outlive this test process's wait loop; dropping the
    // handle does not stop it, and the OS reaps it when the test run ends.
    std::mem::forget(child);
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(60) {
        if graphql_up() {
            return;
        }
        thread::sleep(Duration::from_millis(500));
    }
    panic!("local Sui GraphQL did not start on port 9125");
}

fn sui(args: &[&str]) -> serde_json::Value {
    sui_in(args, None)
}

fn sui_in(args: &[&str], dir: Option<&Path>) -> serde_json::Value {
    let mut command = Command::new("sui");
    command.args(args);
    if let Some(dir) = dir {
        command.current_dir(dir);
    }
    let output = command
        .output()
        .unwrap_or_else(|e| panic!("sui {args:?}: {e}"));
    assert!(
        output.status.success(),
        "sui {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "sui {args:?} did not print JSON ({e}): {}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

fn published_package(doc: &serde_json::Value) -> String {
    doc["objectChanges"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["type"] == "published")
        .and_then(|c| c["packageId"].as_str())
        .expect("publish names a package")
        .to_string()
}

fn upgrade_cap(doc: &serde_json::Value) -> String {
    doc["objectChanges"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| {
            c["objectType"]
                .as_str()
                .is_some_and(|t| t.contains("UpgradeCap"))
        })
        .and_then(|c| c["objectId"].as_str())
        .expect("publish creates an UpgradeCap")
        .to_string()
}

fn write_package(dir: &Path, body: &str) {
    fs::create_dir_all(dir.join("sources")).unwrap();
    fs::write(
        dir.join("Move.toml"),
        "[package]\nname = \"pubpkg\"\nedition = \"2024\"\n\n[addresses]\npubpkg = \"0x0\"\n",
    )
    .unwrap();
    fs::write(dir.join("sources/counter.move"), body).unwrap();
}

fn previous_env() -> String {
    let output = Command::new("sui")
        .args(["client", "active-env"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn fund_and_switch() {
    let _ = Command::new("sui")
        .args(["client", "switch", "--env", "local"])
        .status();
    let addr = String::from_utf8(
        Command::new("sui")
            .args(["client", "active-address"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let addr = addr.trim();
    let status = Command::new("curl")
        .args([
            "-sS",
            "-X",
            "POST",
            "http://127.0.0.1:9123/gas",
            "-H",
            "content-type: application/json",
            "-d",
            &format!("{{\"FixedAmountRequest\":{{\"recipient\":\"{addr}\"}}}}"),
        ])
        .status()
        .unwrap();
    assert!(status.success(), "local faucet request failed");
    thread::sleep(Duration::from_secs(2));
}

fn replay_source(digest: &str, source_dir: &Path, out: &Path) -> (Vec<String>, Vec<i64>) {
    let output = Command::new(env!("CARGO_BIN_EXE_codetracer-move-recorder"))
        .args([
            "replay",
            "--digest",
            digest,
            "--node",
            GRAPHQL,
            "--source-dir",
            source_dir.to_str().unwrap(),
            "--out-dir",
            out.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "replay failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let ct = fs::read_dir(out)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|e| e == "ct"))
        .expect("recording");
    let doc = codetracer_move_recorder::positions::container_positions(&ct).unwrap();
    let paths = doc["paths"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p.as_str().unwrap().to_string())
        .collect();
    let lines = doc["line"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l.as_i64().unwrap())
        .collect();
    (paths, lines)
}

#[test]
fn first_publish_and_upgrade_map_onto_local_sources() {
    require_sui("first_publish_and_upgrade_map_onto_local_sources");
    let restore = previous_env();
    ensure_local_node();
    fund_and_switch();

    let root = tempfile::tempdir().unwrap();
    let package = root.path().join("pubpkg");
    write_package(
        &package,
        "module pubpkg::counter {\n    public fun value(): u64 { 7 }\n}\n",
    );

    let published = sui_in(
        &[
            "client",
            "test-publish",
            ".",
            "--gas-budget",
            "200000000",
            "--build-env",
            "testnet",
            "--json",
        ],
        Some(&package),
    );
    let package_id = published_package(&published);
    let cap = upgrade_cap(&published);
    // CONTROL: the build folder still names address 0x0 after the publish.
    let debug: serde_json::Value = serde_json::from_slice(
        &fs::read(package.join("build/pubpkg/debug_info/counter.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        debug["module_name"][0].as_str().unwrap(),
        "0000000000000000000000000000000000000000000000000000000000000000"
    );
    assert_ne!(
        package_id.trim_start_matches("0x"),
        debug["module_name"][0].as_str().unwrap()
    );

    let call = sui(&[
        "client",
        "call",
        "--package",
        &package_id,
        "--module",
        "counter",
        "--function",
        "value",
        "--gas-budget",
        "10000000",
        "--json",
    ]);
    let digest = call["digest"].as_str().unwrap();
    thread::sleep(Duration::from_secs(2));
    let out = root.path().join("out-publish");
    let (paths, lines) = replay_source(digest, &package, &out);
    assert!(
        paths.iter().any(|p| p.ends_with("counter.move")),
        "first publish must map onto the local source; paths={paths:?}"
    );
    assert!(
        lines.contains(&2),
        "value() is on line 2 of the published source; lines={lines:?}"
    );

    write_package(
        &package,
        "module pubpkg::counter {\n    // upgraded\n    public fun value(): u64 {\n        8\n    }\n}\n",
    );
    let upgraded = sui_in(
        &[
            "client",
            "test-upgrade",
            ".",
            "--upgrade-capability",
            &cap,
            "--gas-budget",
            "200000000",
            "--build-env",
            "testnet",
            "--json",
        ],
        Some(&package),
    );
    let new_id = published_package(&upgraded);
    let call = sui(&[
        "client",
        "call",
        "--package",
        &new_id,
        "--module",
        "counter",
        "--function",
        "value",
        "--gas-budget",
        "10000000",
        "--json",
    ]);
    let digest = call["digest"].as_str().unwrap();
    thread::sleep(Duration::from_secs(2));
    let out = root.path().join("out-upgrade");
    let (paths, lines) = replay_source(digest, &package, &out);
    assert!(
        paths.iter().any(|p| p.ends_with("counter.move")),
        "upgrade must map onto the rebuilt source; paths={paths:?}"
    );
    assert!(
        lines.contains(&4),
        "upgraded value() body is on line 4; lines={lines:?}"
    );
    // CONTROL: the pre-upgrade body was on line 2.
    assert!(
        !lines.contains(&2),
        "upgrade recording still used the old source line; lines={lines:?}"
    );
    if !restore.is_empty() {
        let _ = Command::new("sui")
            .args(["client", "switch", "--env", &restore])
            .status();
    }
}
