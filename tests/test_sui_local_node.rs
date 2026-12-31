//! A real transaction on a real local Sui node, replayed with its author's
//! sources.
//!
//! The test starts its own local network (`sui start --force-regenesis
//! --with-indexer --with-graphql`, on free ports, with its own client
//! configuration), publishes a small package for the first time, calls it,
//! upgrades it and calls the new version.  Each transaction is replayed with
//! `codetracer-move-recorder replay --source-dir`, and every step of the
//! package's functions is compared with the source: the file, the line, and
//! every variable's name and value.
//!
//! The first publish is the case that decides how sources are matched: the
//! package's build names address `0x0`, while the trace names the address
//! the chain gave it, so the two can only be matched by their bytecode.
//!
//! `sui` and PostgreSQL's `initdb` must be on `PATH` (the dev shell provides
//! both).  Without them the test fails by name; it never skips.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::net::{TcpListener, TcpStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use common::prerequisites::{require_ct_print, require_sui};
use serde_json::Value;

const TEST: &str = "test_sui_local_node";

/// Version 1 of the package: a loop, a call and two events.
const SOURCE_V1: &str = "\
module counter_demo::counter_demo;

use sui::event;

public struct Summed has copy, drop {
    total: u64,
    steps: u64,
}

fun add_up(n: u64): u64 {
    let mut sum = 0;
    let mut i = 1;
    while (i <= n) {
        sum = sum + i;
        i = i + 1;
    };
    sum
}

public fun run(n: u64) {
    let total = add_up(n);
    let doubled = total * 2;
    event::emit(Summed { total, steps: n });
    let after = doubled + 1;
    event::emit(Summed { total: after, steps: n });
}
";

/// Version 2: one line more above the functions (every line moves down by
/// one) and a different factor, so its bytecode differs from version 1.
const SOURCE_V2: &str = "\
module counter_demo::counter_demo;

use sui::event;

// Version 2 triples instead of doubling.
public struct Summed has copy, drop {
    total: u64,
    steps: u64,
}

fun add_up(n: u64): u64 {
    let mut sum = 0;
    let mut i = 1;
    while (i <= n) {
        sum = sum + i;
        i = i + 1;
    };
    sum
}

public fun run(n: u64) {
    let total = add_up(n);
    let doubled = total * 3;
    event::emit(Summed { total, steps: n });
    let after = doubled + 1;
    event::emit(Summed { total: after, steps: n });
}
";

const MOVE_TOML: &str = "[package]\nname = \"counter_demo\"\nedition = \"2024\"\n";

fn require_initdb() {
    let found = Command::new("initdb")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    assert!(
        found,
        "{TEST} requires PostgreSQL's `initdb` and `postgres` on PATH: `sui start \
         --with-indexer` runs its own database, and `sui replay` reads a local network \
         only through the GraphQL service that needs it. Run the tests inside the Nix dev \
         shell (`nix develop`), which provides them. The test fails rather than skips."
    );
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .expect("a free local port")
        .port()
}

/// The local network.  Started in a process group of its own, so the
/// database and the services it starts end with it.
struct LocalNode {
    child: Child,
    rpc: String,
    faucet: String,
    graphql: String,
    log: PathBuf,
}

impl LocalNode {
    fn start(home: &Path) -> Self {
        let (rpc_port, faucet_port, store_port, graphql_port) =
            (free_port(), free_port(), free_port(), free_port());
        let log = home.join("node.log");
        let tmp = home.join("node-tmp");
        fs::create_dir_all(&tmp).unwrap();
        let child = Command::new("sui")
            .args([
                "start",
                "--force-regenesis",
                "--committee-size",
                "1",
                "--fullnode-rpc-port",
                &rpc_port.to_string(),
                &format!("--with-faucet=127.0.0.1:{faucet_port}"),
                &format!("--with-consistent-store=127.0.0.1:{store_port}"),
                &format!("--with-graphql=127.0.0.1:{graphql_port}"),
                "--with-indexer",
            ])
            .env("SUI_CONFIG_DIR", home.join("node-config"))
            .env("TMPDIR", &tmp)
            .stdin(Stdio::null())
            .stdout(fs::File::create(&log).unwrap())
            .stderr(fs::File::create(home.join("node.err")).unwrap())
            .process_group(0)
            .spawn()
            .unwrap_or_else(|e| panic!("{TEST}: `sui start` could not be run: {e}"));
        let mut node = LocalNode {
            child,
            rpc: format!("http://127.0.0.1:{rpc_port}"),
            faucet: format!("http://127.0.0.1:{faucet_port}/v2/gas"),
            graphql: format!("http://127.0.0.1:{graphql_port}/graphql"),
            log,
        };
        let started = Instant::now();
        while TcpStream::connect(("127.0.0.1", graphql_port)).is_err()
            || TcpStream::connect(("127.0.0.1", rpc_port)).is_err()
        {
            if let Some(status) = node.child.try_wait().unwrap() {
                panic!(
                    "{TEST}: the local network exited with {status} before it served \
                     GraphQL; its stderr: {}",
                    fs::read_to_string(home.join("node.err")).unwrap_or_default()
                );
            }
            assert!(
                started.elapsed() < Duration::from_secs(180),
                "{TEST}: the local network served no GraphQL within 180 s (log {})",
                node.log.display()
            );
            thread::sleep(Duration::from_millis(500));
        }
        node
    }
}

impl Drop for LocalNode {
    fn drop(&mut self) {
        let group = format!("-{}", self.child.id());
        let _ = Command::new("kill").args(["-TERM", "--", &group]).status();
        let ended = Instant::now();
        while ended.elapsed() < Duration::from_secs(20) {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                break;
            }
            thread::sleep(Duration::from_millis(200));
        }
        let _ = Command::new("kill").args(["-KILL", "--", &group]).status();
        let _ = self.child.wait();
    }
}

/// A `sui client` with its own configuration.
struct Client {
    config: PathBuf,
}

impl Client {
    fn new(home: &Path, node: &LocalNode) -> Self {
        let config = home.join("client").join("client.yaml");
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        let client = Client { config };
        // `-y` writes a configuration with a new key; its `local`
        // environment names the default port, which this node does not use.
        client.run(&["-y", "envs"], None);
        let text = fs::read_to_string(&client.config).unwrap();
        let text = text.replace("http://127.0.0.1:9000", &node.rpc);
        assert!(text.contains(&node.rpc), "no local environment in {text}");
        fs::write(&client.config, text).unwrap();
        client.run(&["switch", "--env", "local"], None);
        let started = Instant::now();
        loop {
            let out = client.command(&["faucet", "--url", &node.faucet], None);
            if out.status.success() {
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(120),
                "{TEST}: the faucet gave no coins: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            thread::sleep(Duration::from_secs(2));
        }
        // The faucet answers before the coins are visible.
        let started = Instant::now();
        while !client
            .run(&["gas", "--json"], None)
            .to_lowercase()
            .contains("balance")
        {
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "{TEST}: no gas coin arrived"
            );
            thread::sleep(Duration::from_secs(1));
        }
        client
    }

    fn command(&self, args: &[&str], dir: Option<&Path>) -> std::process::Output {
        let mut command = Command::new("sui");
        command
            .arg("client")
            .arg("--client.config")
            .arg(&self.config)
            .args(args)
            .stdin(Stdio::null());
        if let Some(dir) = dir {
            command.current_dir(dir);
        }
        command
            .output()
            .unwrap_or_else(|e| panic!("{TEST}: `sui client {args:?}` could not be run: {e}"))
    }

    fn run(&self, args: &[&str], dir: Option<&Path>) -> String {
        let out = self.command(args, dir);
        assert!(
            out.status.success(),
            "{TEST}: `sui client {args:?}` failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn json(&self, args: &[&str], dir: Option<&Path>) -> Value {
        let text = self.run(args, dir);
        let start = text.find(['{', '[']).unwrap_or(0);
        serde_json::from_str(&text[start..]).unwrap_or_else(|e| {
            panic!("{TEST}: `sui client {args:?}` printed no JSON ({e}): {text}")
        })
    }
}

fn copy_tree(from: &Path, to: &Path) {
    let status = Command::new("cp").arg("-r").arg(from).arg(to).status();
    assert!(
        status.is_ok_and(|s| s.success()),
        "copy {} to {}",
        from.display(),
        to.display()
    );
}

fn write_package(dir: &Path, source: &str) {
    fs::create_dir_all(dir.join("sources")).unwrap();
    fs::write(dir.join("Move.toml"), MOVE_TOML).unwrap();
    fs::write(dir.join("sources").join("counter_demo.move"), source).unwrap();
}

fn object_change<'a>(doc: &'a Value, kind: &str, type_suffix: Option<&str>) -> &'a Value {
    doc["objectChanges"]
        .as_array()
        .expect("objectChanges")
        .iter()
        .find(|change| {
            change["type"] == kind
                && type_suffix.is_none_or(|suffix| {
                    change["objectType"]
                        .as_str()
                        .is_some_and(|t| t.ends_with(suffix))
                })
        })
        .unwrap_or_else(|| panic!("no {kind} object change in {doc}"))
}

/// POST a GraphQL query to the local node and return the response body.
fn graphql(url: &str, query: &str) -> String {
    use std::io::{Read, Write};
    let rest = url.strip_prefix("http://").expect("http url");
    let (host, path) = rest.split_once('/').expect("url path");
    let body = serde_json::json!({ "query": query }).to_string();
    let Ok(mut stream) = TcpStream::connect(host) else {
        return String::new();
    };
    let request = format!(
        "POST /{path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut response = String::new();
    if stream.write_all(request.as_bytes()).is_ok() {
        let _ = stream.read_to_string(&mut response);
    }
    response
}

/// Wait until the node's GraphQL service, which `sui replay` reads, has
/// indexed the transaction.
fn wait_indexed(node: &LocalNode, digest: &str) {
    let query = format!("{{ transaction(digest: \"{digest}\") {{ digest }} }}");
    let started = Instant::now();
    while !graphql(&node.graphql, &query).contains(&format!("\"digest\":\"{digest}\"")) {
        assert!(
            started.elapsed() < Duration::from_secs(120),
            "{TEST}: GraphQL did not index {digest} within 120 s"
        );
        thread::sleep(Duration::from_millis(500));
    }
}

fn call_run(client: &Client, package: &str, n: u64) -> String {
    let doc = client.json(
        &[
            "call",
            "--json",
            "--package",
            package,
            "--module",
            "counter_demo",
            "--function",
            "run",
            "--args",
            &n.to_string(),
        ],
        None,
    );
    assert_eq!(doc["effects"]["status"]["status"], "success", "{doc}");
    doc["digest"].as_str().expect("digest").to_string()
}

/// One recorded step: function, file, line and variables in order.
#[derive(Debug, Clone)]
struct Step {
    function: String,
    path: String,
    line: i64,
    vars: Vec<(String, String)>,
}

fn value_text(value: &Value) -> String {
    match value["kind"].as_str() {
        Some("Int") => value["i"].to_string(),
        Some("Struct") => format!(
            "{{{}}}",
            value["field_values"]
                .as_array()
                .map(|fields| fields.iter().map(value_text).collect::<Vec<_>>().join(","))
                .unwrap_or_default()
        ),
        _ => value.to_string(),
    }
}

struct Recording {
    steps: Vec<Step>,
    doc: Value,
    stderr: String,
}

/// Replay `digest` through the recorder and decode the bundle.
fn record(
    node: &LocalNode,
    digest: &str,
    replay_dir: &Path,
    source_dir: Option<&Path>,
    out: &Path,
) -> Recording {
    let mut command = Command::new(env!("CARGO_BIN_EXE_codetracer-move-recorder"));
    command
        .args(["replay", "--digest", digest, "--node", &node.graphql])
        .arg("--replay-dir")
        .arg(replay_dir)
        .arg("--out-dir")
        .arg(out)
        .stdin(Stdio::null());
    if let Some(dir) = source_dir {
        command.arg("--source-dir").arg(dir);
    }
    let output = command.output().expect("run the recorder");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        output.status.success(),
        "{TEST}: replay of {digest} failed: {stderr}"
    );
    let ct = fs::read_dir(out)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .find(|p| p.extension().is_some_and(|x| x == "ct"))
        .unwrap_or_else(|| panic!("no .ct in {}", out.display()));
    let printed = Command::new(require_ct_print(TEST))
        .arg("--full")
        .arg(&ct)
        .output()
        .expect("run ct-print");
    assert!(printed.status.success(), "ct-print failed");
    let doc: Value = serde_json::from_slice(&printed.stdout).expect("ct-print JSON");
    let steps = doc["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "step")
        .map(|e| Step {
            function: e["function"].as_str().unwrap_or_default().to_string(),
            path: e["path"].as_str().unwrap_or_default().to_string(),
            line: e["line"].as_i64().unwrap_or_default(),
            vars: e["vars"]
                .as_array()
                .map(|vars| {
                    vars.iter()
                        .map(|v| {
                            (
                                v["varname"].as_str().unwrap_or_default().to_string(),
                                value_text(&v["value"]),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default(),
        })
        .collect();
    Recording { steps, doc, stderr }
}

/// What a correct recording of `run(n)` is, computed from the source: the
/// lines each function steps through, in order (repeats of a line next to
/// each other folded), and the value every assignment gives.
struct Expected {
    /// The lines of each function, signature to closing brace.
    add_up_span: std::ops::RangeInclusive<i64>,
    run_span: std::ops::RangeInclusive<i64>,
    add_up_lines: Vec<i64>,
    run_lines: Vec<i64>,
    /// Variable -> values in the order they are assigned.
    add_up_values: BTreeMap<&'static str, Vec<String>>,
    run_values: BTreeMap<&'static str, Vec<String>>,
    events: Vec<(u64, u64)>,
}

fn expected(n: u64, factor: u64, shift: i64) -> Expected {
    let line = |l: i64| l + shift;
    let mut add_up_lines = vec![line(11), line(12), line(13)];
    let (mut sums, mut is) = (vec!["0".to_string()], vec!["1".to_string()]);
    let (mut sum, mut i) = (0u64, 1u64);
    while i <= n {
        add_up_lines.extend([line(14), line(15), line(13)]);
        sum += i;
        i += 1;
        sums.push(sum.to_string());
        is.push(i.to_string());
    }
    add_up_lines.push(line(17));
    let total = sum;
    let doubled = total * factor;
    Expected {
        add_up_span: line(10)..=line(18),
        run_span: line(20)..=line(26),
        add_up_lines,
        run_lines: vec![line(21), line(22), line(23), line(24), line(25)],
        add_up_values: BTreeMap::from([("n", vec![n.to_string()]), ("sum", sums), ("i", is)]),
        run_values: BTreeMap::from([
            ("n", vec![n.to_string()]),
            ("total", vec![total.to_string()]),
            ("doubled", vec![doubled.to_string()]),
        ]),
        events: vec![(total, n), (doubled + 1, n)],
    }
}

fn folded(lines: impl Iterator<Item = i64>) -> Vec<i64> {
    let mut out: Vec<i64> = Vec::new();
    for line in lines {
        if out.last() != Some(&line) {
            out.push(line);
        }
    }
    out
}

/// The text of each step of `functions`, read where the recording names it
/// (a relative path is relative to the replay folder `base`), before the
/// originals are put out of reach: `(path, line, text)`.
#[allow(clippy::type_complexity)]
fn step_lines(
    rec: &Recording,
    base: &Path,
    functions: &[&str],
) -> Vec<(String, i64, String, String)> {
    let mut lines = Vec::new();
    for f in functions {
        let steps: Vec<&Step> = rec.steps.iter().filter(|s| s.function == *f).collect();
        assert!(!steps.is_empty(), "{TEST}: no step of {f}");
        for step in steps {
            let text = fs::read_to_string(base.join(&step.path)).unwrap();
            let line = text
                .lines()
                .nth(step.line as usize - 1)
                .unwrap()
                .to_string();
            lines.push((step.path.clone(), step.line, line, text));
        }
    }
    lines
}

/// The moved recording carries every one of those lines in its `files/`.
/// The recording's files/ holds the files its steps stand on and nothing
/// else: no module the replay loaded and no step went through.
fn assert_only_stepped_files(rec: &Recording, out: &Path, what: &str) {
    let stepped: std::collections::BTreeSet<PathBuf> = rec
        .steps
        .iter()
        .filter_map(|s| {
            codetracer_move_recorder::converter::recording_file_name(Path::new(&s.path))
        })
        .collect();
    let root = out.join("files");
    let carried: std::collections::BTreeSet<PathBuf> = walkdir::WalkDir::new(&root)
        .into_iter()
        .map(|e| e.unwrap())
        .filter(|e| e.file_type().is_file())
        .map(|e| e.path().strip_prefix(&root).unwrap().to_path_buf())
        .collect();
    assert!(!carried.is_empty(), "{what}: files/ is empty");
    let extra: Vec<_> = carried.difference(&stepped).collect();
    assert!(
        extra.is_empty(),
        "{what}: files/ carries files no step stands on: {extra:?}"
    );
    let missing: Vec<_> = stepped.difference(&carried).collect();
    assert!(
        missing.is_empty(),
        "{what}: files/ lacks files a step stands on: {missing:?}"
    );
}

fn assert_carried(moved: &Path, lines: &[(String, i64, String, String)], what: &str) {
    for (path, line, want, whole) in lines {
        let name = codetracer_move_recorder::converter::recording_file_name(Path::new(path))
            .unwrap_or_else(|| panic!("{what}: {path} names no file"));
        let copy = moved.join("files").join(name);
        let text = fs::read_to_string(&copy)
            .unwrap_or_else(|e| panic!("{what}: {} is not carried: {e}", copy.display()));
        assert_eq!(
            text.lines().nth(*line as usize - 1),
            Some(want.as_str()),
            "{what}: line {line} of {path} from files/"
        );
        assert_eq!(&text, whole, "{what}: the copy of {path} is the whole text");
    }
}

/// The variables a function's source declares (parameters and `let`s).
fn source_names(function: &str) -> &'static [&'static str] {
    match function {
        "add_up" => &["n", "sum", "i"],
        "run" => &["n", "total", "doubled", "after"],
        _ => &[],
    }
}

/// Every step of the package's functions is on the author's file, on the
/// lines and with the values the source gives, names only variables the
/// function's source declares, and each function's parameter stands on
/// that function's own first step.
fn assert_on_source(rec: &Recording, source_file: &Path, want: &Expected, what: &str) {
    let source = fs::canonicalize(source_file).unwrap();
    // Every step of add_up and run, and every step on the author's file.
    // A step on that file belongs to the function whose lines hold it: a
    // call with no body of its own (the native `emit`) starts on its
    // caller's step, and the decoder then names the step after it.
    let ours: Vec<Step> = rec
        .steps
        .iter()
        .filter(|s| {
            s.function == "add_up"
                || s.function == "run"
                || (Path::new(&s.path) == source && s.function != "<toplevel>")
        })
        .map(|s| {
            let mut s = s.clone();
            if Path::new(&s.path) == source {
                if want.add_up_span.contains(&s.line) {
                    s.function = "add_up".to_string();
                } else if want.run_span.contains(&s.line) {
                    s.function = "run".to_string();
                }
            }
            s
        })
        .collect();
    assert!(
        !ours.is_empty(),
        "{what}: no step of add_up or run: {:?}",
        rec.steps
    );
    for step in &ours {
        assert_eq!(
            Path::new(&step.path),
            source,
            "{what}: a step of {} is not on the author's file: {step:?}",
            step.function
        );
        for (name, _) in &step.vars {
            assert!(
                source_names(&step.function).contains(&name.as_str()),
                "{what}: step {step:?} of {} names `{name}`, which its source does not declare",
                step.function
            );
        }
    }
    let lines_of = |f: &str| folded(ours.iter().filter(|s| s.function == f).map(|s| s.line));
    assert_eq!(
        lines_of("add_up"),
        want.add_up_lines,
        "{what}: lines of add_up"
    );
    assert_eq!(lines_of("run"), want.run_lines, "{what}: lines of run");
    let values_of = |f: &str, name: &str| -> Vec<String> {
        let all: Vec<String> = ours
            .iter()
            .filter(|s| s.function == f)
            .flat_map(|s| {
                s.vars
                    .iter()
                    .filter(|(n, _)| n == name)
                    .map(|(_, v)| v.clone())
            })
            .collect();
        // A value is shown on each step it is read or written; the
        // assignments are where it changes.
        let mut changes: Vec<String> = Vec::new();
        for v in all {
            if changes.last() != Some(&v) {
                changes.push(v);
            }
        }
        changes
    };
    for (name, values) in &want.add_up_values {
        assert_eq!(
            &values_of("add_up", name),
            values,
            "{what}: values of add_up's `{name}`"
        );
    }
    for (name, values) in &want.run_values {
        assert_eq!(
            &values_of("run", name),
            values,
            "{what}: values of run's `{name}`"
        );
    }
    // Each function's parameter stands once on its own first step.
    for f in ["run", "add_up"] {
        let first = ours.iter().find(|s| s.function == f).unwrap();
        let count = first.vars.iter().filter(|(n, _)| n == "n").count();
        assert_eq!(count, 1, "{what}: `n` on {f}'s first step: {first:?}");
    }
    let events: Vec<(u64, u64)> = rec.doc["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "io" && e["metadata"] == "MoveEvent")
        .map(|e| {
            let payload: Value = serde_json::from_str(e["text"].as_str().unwrap()).unwrap();
            (
                payload["fields"]["total"].as_u64().unwrap(),
                payload["fields"]["steps"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(events, want.events, "{what}: emitted events");
}

fn assert_on_disassembly(rec: &Recording, what: &str) {
    let ours: Vec<&Step> = rec
        .steps
        .iter()
        .filter(|s| s.function == "add_up" || s.function == "run")
        .collect();
    assert!(!ours.is_empty(), "{what}: no step of add_up or run");
    for step in &ours {
        assert!(
            step.path.ends_with("/bytecode/counter_demo.mvb"),
            "{what}: a step is not on the replayed disassembly: {step:?}"
        );
    }
    // Control for the rule that drops stack values from source lines: on
    // the disassembly they are the content, and stay.
    assert!(
        ours.iter()
            .any(|s| s.vars.iter().any(|(n, _)| n == "stack_top")),
        "{what}: no disassembly step carries stack_top"
    );
}

#[test]
fn a_published_and_an_upgraded_package_replay_onto_their_sources() {
    require_sui(TEST);
    require_initdb();
    require_ct_print(TEST);
    let home = tempfile::Builder::new()
        .prefix("sui-local-node-")
        .tempdir()
        .unwrap();
    let home = home.path();
    let node = LocalNode::start(home);
    let client = Client::new(home, &node);

    // Version 1, published for the first time: its build says 0x0.
    let v1 = home.join("v1");
    write_package(&v1, SOURCE_V1);
    let published = client.json(
        &["test-publish", "--build-env", "testnet", "--json", "."],
        Some(&v1),
    );
    let package_v1 = object_change(&published, "published", None)["packageId"]
        .as_str()
        .unwrap()
        .to_string();
    let cap = object_change(&published, "created", Some("::package::UpgradeCap"))["objectId"]
        .as_str()
        .unwrap()
        .to_string();
    let debug_json = v1.join("build/counter_demo/debug_info/counter_demo.json");
    let built: Value = serde_json::from_slice(&fs::read(&debug_json).unwrap()).unwrap();
    assert!(
        built["module_name"][0]
            .as_str()
            .unwrap()
            .trim_start_matches('0')
            .is_empty(),
        "precondition: the first build names address 0x0, it names {}",
        built["module_name"][0]
    );
    let digest_v1 = call_run(&client, &package_v1, 4);
    wait_indexed(&node, &digest_v1);
    let replays = home.join("replays");

    let rec = record(&node, &digest_v1, &replays, Some(&v1), &home.join("out-v1"));
    assert_on_source(
        &rec,
        &v1.join("sources/counter_demo.move"),
        &expected(4, 2, 0),
        "v1 on v1",
    );

    // The recording carries its sources: moved elsewhere, with the package
    // out of reach, the lines of run's steps and of the steps counted for
    // emit read from its files/ alone.
    let tx_dir = replays.join(&digest_v1);
    let lines = step_lines(&rec, &tx_dir, &["run", "emit"]);
    assert_only_stepped_files(&rec, &home.join("out-v1"), "v1 on v1");
    let moved = home.join("moved/out-v1");
    fs::create_dir_all(moved.parent().unwrap()).unwrap();
    fs::rename(home.join("out-v1"), &moved).unwrap();
    let hidden = home.join("v1-out-of-reach");
    fs::rename(&v1, &hidden).unwrap();
    assert!(!v1.exists());
    assert_carried(&moved, &lines, "v1 on v1, moved");
    fs::rename(&hidden, &v1).unwrap();

    // A run interrupted in that folder leaves its mark: the next run
    // replays again over the artifacts the earlier one left, which `sui`
    // refuses unless it is told to overwrite them.
    let tx_dir = replays.join(&digest_v1);
    assert!(tx_dir.join("trace.json.zst").is_file(), "the kept trace");
    // Its trace is unreadable, so converting it instead of replaying
    // again would fail.
    fs::write(tx_dir.join("trace.json.zst"), b"not a trace").unwrap();
    fs::write(tx_dir.join("replay.in-progress"), "{}").unwrap();
    let rec = record(
        &node,
        &digest_v1,
        &replays,
        Some(&v1),
        &home.join("out-v1-again"),
    );
    assert_on_source(
        &rec,
        &v1.join("sources/counter_demo.move"),
        &expected(4, 2, 0),
        "v1 after an interrupted run",
    );
    assert!(
        !tx_dir.join("replay.in-progress").exists(),
        "the mark is cleared"
    );

    // The same transaction without sources stays on the disassembly.
    let rec = record(&node, &digest_v1, &replays, None, &home.join("out-v1-dis"));
    assert_on_disassembly(&rec, "v1 without sources");
    // A disassembly step's text travels too, under its relative name.
    let lines = step_lines(&rec, &replays.join(&digest_v1), &["run"]);
    assert_only_stepped_files(&rec, &home.join("out-v1-dis"), "v1 without sources");
    let moved = home.join("moved/out-v1-dis");
    fs::rename(home.join("out-v1-dis"), &moved).unwrap();
    assert_carried(&moved, &lines, "v1 without sources, moved");

    // Recorded again into one folder, first on sources and then without:
    // the second recording's files/ holds no text of the first.
    let same = home.join("out-same");
    record(&node, &digest_v1, &replays, Some(&v1), &same);
    let carried_source = same.join("files").join(
        codetracer_move_recorder::converter::recording_file_name(
            &fs::canonicalize(v1.join("sources/counter_demo.move")).unwrap(),
        )
        .unwrap(),
    );
    assert!(carried_source.is_file(), "{}", carried_source.display());
    record(&node, &digest_v1, &replays, None, &same);
    assert!(
        !carried_source.exists(),
        "the first recording's source was left in files/"
    );

    // Two copies of the same package both fit: the source is not certain,
    // and neither is used.
    let copies = home.join("copies");
    fs::create_dir_all(&copies).unwrap();
    for name in ["a", "b"] {
        copy_tree(&v1, &copies.join(name));
    }
    let rec = record(
        &node,
        &digest_v1,
        &replays,
        Some(&copies),
        &home.join("out-copies"),
    );
    assert_on_disassembly(&rec, "two fitting copies");
    assert!(
        rec.stderr.contains("not certain")
            && rec.stderr.contains(&copies.join("a").display().to_string())
            && rec.stderr.contains(&copies.join("b").display().to_string()),
        "two fitting copies: the warning names both: {}",
        rec.stderr
    );

    // A source edited after its build is not the text the bytecode's
    // lines refer to: not used, and named.
    let file = v1.join("sources/counter_demo.move");
    fs::write(&file, format!("// edited after the build\n{SOURCE_V1}")).unwrap();
    let rec = record(
        &node,
        &digest_v1,
        &replays,
        Some(&v1),
        &home.join("out-edited"),
    );
    fs::write(&file, SOURCE_V1).unwrap();
    assert_on_disassembly(&rec, "an edited source");
    assert!(
        rec.stderr.contains("is not the text it was built from"),
        "an edited source: {}",
        rec.stderr
    );

    // Version 2, an upgrade: the trace names a new storage id.
    // The upgrade is built from a copy that keeps version 1's publication
    // record, pointed at the copy.
    let v2 = home.join("v2");
    copy_tree(&v1, &v2);
    fs::write(v2.join("sources").join("counter_demo.move"), SOURCE_V2).unwrap();
    let pubfile = fs::read_to_string(v2.join("Pub.local.toml")).unwrap();
    fs::write(
        v2.join("Pub.local.toml"),
        pubfile.replace(&v1.display().to_string(), &v2.display().to_string()),
    )
    .unwrap();
    let upgraded = client.json(
        &[
            "test-upgrade",
            "--build-env",
            "testnet",
            "--upgrade-capability",
            &cap,
            "--json",
            ".",
        ],
        Some(&v2),
    );
    let package_v2 = object_change(&upgraded, "published", None)["packageId"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(package_v1, package_v2);
    let digest_v2 = call_run(&client, &package_v2, 3);
    wait_indexed(&node, &digest_v2);

    let rec = record(&node, &digest_v2, &replays, Some(&v2), &home.join("out-v2"));
    assert_on_source(
        &rec,
        &v2.join("sources/counter_demo.move"),
        &expected(3, 3, 1),
        "v2 on v2",
    );

    // Version 1's transaction with version 2's sources: not the bytecode
    // that ran, so the disassembly, and the module is named.
    let rec = record(
        &node,
        &digest_v1,
        &replays,
        Some(&v2),
        &home.join("out-v1-on-v2"),
    );
    assert_on_disassembly(&rec, "v1 with v2 sources");
    assert!(
        rec.stderr.contains("is not the bytecode that ran"),
        "v1 with v2 sources: {}",
        rec.stderr
    );

    // Version 1's transaction with both versions present: only v1 fits.
    let both = home.join("both");
    fs::create_dir_all(&both).unwrap();
    copy_tree(&v1, &both.join("v1"));
    copy_tree(&v2, &both.join("v2"));
    let rec = record(
        &node,
        &digest_v1,
        &replays,
        Some(&both),
        &home.join("out-v1-both"),
    );
    assert_on_source(
        &rec,
        // The build's debug info names the file it was compiled from.
        &v1.join("sources/counter_demo.move"),
        &expected(4, 2, 0),
        "v1 among v1 and v2",
    );
}
