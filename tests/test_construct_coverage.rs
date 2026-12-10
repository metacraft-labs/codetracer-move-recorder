//! Move language construct coverage, pinned against real recordings.
//!
//! Every test here converts a trace that `sui move test --trace` captured
//! from a fixture program under `test-programs/move/` (one fixture per
//! construct family: abilities, phantom types, `TxContext`, the Sui object
//! lifecycle, dynamic fields, enums, `Option`, vector and string
//! operations, hash builtins, events, `friend` and `public(package)`
//! visibility, natives, address literals, module `init`, multi-test
//! modules, integer widths and ability-constrained generics). The traces
//! and the compiler debug info beside them are produced by
//! `test-programs/move/capture-construct-traces.sh`;
//! `test_construct_traces_are_captures_of_their_fixtures` re-runs that
//! capture and fails when a committed trace is not what the toolchain
//! records for the fixture program next to it, so a trace written by hand
//! cannot stand in for an execution.
//!
//! The conversion runs with per-PC source-line resolution from the debug
//! info (the `record foo.move` flow), so steps are real source positions.
//! Each produced `.ct` container is decoded with
//! `ct-print --full --strip-paths`, and assertions are exact: counts with
//! `assert_eq!`, call order, decoded argument and return values.
//!
//! Prerequisites: `ct-print` (built in the sibling
//! `codetracer-trace-format-nim` checkout) and, for the capture check, the
//! `sui` CLI. A missing prerequisite fails the test; nothing is skipped.
//!
//! Mocks: none. The traces are recordings of the Move VM.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use codetracer_move_recorder::converter::{self, ConverterOptions};
use codetracer_move_recorder::move_debug_info::DebugInfo;
use codetracer_move_recorder::source_map::SourceMapResolver;
use codetracer_trace_types::TraceLowLevelEvent;
use codetracer_trace_writer_nim::non_streaming_trace_writer::NonStreamingTraceWriter;
use common::prerequisites::{require_ct_print, require_sui};
use serde_json::Value;

// ===========================================================================
// Helpers
// ===========================================================================

fn move_programs() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test-programs/move")
}

/// Convert `<package>/traces/<trace>.json.zst` with `<package>/sources/<source>`
/// as the program, and return `ct-print --full --strip-paths` as JSON.
fn record(test_name: &str, package: &str, trace: &str, source: &str) -> Value {
    record_in(
        test_name,
        &move_programs().join(package),
        package,
        trace,
        source,
    )
}

/// [`record`] with the program read from `pkg_dir`, so the converter finds
/// the build tree beside it; the trace still comes from the committed
/// `<package>/traces/`.
fn record_in(test_name: &str, pkg_dir: &Path, package: &str, trace: &str, source: &str) -> Value {
    let ct_print = require_ct_print(test_name);
    let pkg = move_programs().join(package);
    let zst = std::fs::read(pkg.join("traces").join(format!("{trace}.json.zst")))
        .unwrap_or_else(|e| panic!("trace {trace} of {package}: {e}"));
    let mut ndjson = Vec::new();
    std::io::Read::read_to_end(
        &mut zstd::Decoder::new(zst.as_slice()).expect("zstd decoder"),
        &mut ndjson,
    )
    .expect("zstd decompression");

    let tmp = tempfile::TempDir::new().expect("tempdir");
    let out = tmp.path().join("ct-out");
    converter::convert_trace_with_options(
        &ndjson,
        &SourceMapResolver::empty(),
        &pkg_dir.join("sources").join(source),
        &out,
        ConverterOptions::default().with_debug_info_source_lines(),
    )
    .unwrap_or_else(|e| panic!("convert_trace failed for {trace}: {e}"));

    let ct = std::fs::read_dir(&out)
        .expect("read out dir")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .find(|p| p.extension().is_some_and(|x| x == "ct"))
        .unwrap_or_else(|| panic!("no .ct container in {}", out.display()));
    let output = Command::new(&ct_print)
        .args(["--full", "--strip-paths"])
        .arg(&ct)
        .output()
        .expect("spawn ct-print");
    assert!(
        output.status.success(),
        "ct-print --full failed for {trace}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("ct-print --full emits JSON")
}

/// A copy of the fixture package `package` built with `sui move build
/// --test`, so its build tree holds the compiled modules (the package's own
/// and its dependencies') that the repository does not commit.
fn built_package(test_name: &str, package: &str) -> tempfile::TempDir {
    require_sui(test_name);
    let src = move_programs().join(package);
    let tmp = tempfile::TempDir::new().expect("tempdir");
    std::fs::copy(src.join("Move.toml"), tmp.path().join("Move.toml")).expect("copy Move.toml");
    std::fs::create_dir(tmp.path().join("sources")).expect("sources dir");
    for entry in std::fs::read_dir(src.join("sources")).expect("sources") {
        let path = entry.expect("entry").path();
        std::fs::copy(
            &path,
            tmp.path().join("sources").join(path.file_name().unwrap()),
        )
        .expect("copy source");
    }
    let output = Command::new("sui")
        .args(["move", "build", "--test"])
        .current_dir(tmp.path())
        .output()
        .expect("spawn sui move build");
    assert!(
        output.status.success(),
        "sui move build --test failed for {package}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    tmp
}

/// For each call of `function` in the conversion of `<package>/traces/<trace>`
/// (program read from `pkg_dir`), the text of the `MoveCallVisibility` event
/// announcing it, if any.  Read from the converter's own event stream, in
/// the order the events were written: ct-print orders io events by step,
/// which cannot say which of two calls entered at one step an event
/// precedes.
fn announcements(
    pkg_dir: &Path,
    package: &str,
    trace: &str,
    source: &str,
    function: &str,
) -> Vec<Option<String>> {
    let zst = std::fs::read(
        move_programs()
            .join(package)
            .join("traces")
            .join(format!("{trace}.json.zst")),
    )
    .expect("trace");
    let mut ndjson = Vec::new();
    std::io::Read::read_to_end(
        &mut zstd::Decoder::new(zst.as_slice()).expect("zstd decoder"),
        &mut ndjson,
    )
    .expect("zstd decompression");
    let source_path = pkg_dir.join("sources").join(source);
    let mut writer = NonStreamingTraceWriter::new(source, &[]);
    converter::convert_trace_into_writer_with_debug_info(
        &ndjson,
        &source_path,
        DebugInfo::discover(&source_path),
        &mut writer,
        ConverterOptions::default().with_debug_info_source_lines(),
    )
    .expect("conversion succeeds");
    let mut names: Vec<String> = Vec::new();
    let mut pending: Option<String> = None;
    let mut out = Vec::new();
    for event in &writer.events {
        match event {
            TraceLowLevelEvent::Function(f) => names.push(f.name.clone()),
            TraceLowLevelEvent::Event(e) if e.metadata == "MoveCallVisibility" => {
                pending = Some(e.content.clone());
            }
            TraceLowLevelEvent::Call(c) => {
                let announced = pending.take();
                if names[c.function_id.0] == function {
                    out.push(announced);
                }
            }
            _ => {}
        }
    }
    out
}

fn events<'a>(doc: &'a Value, kind: &str) -> Vec<&'a Value> {
    doc["events"]
        .as_array()
        .expect("events array")
        .iter()
        .filter(|e| e["kind"] == kind)
        .collect()
}

fn function_table(doc: &Value) -> Vec<&str> {
    doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .map(|f| f.as_str().expect("function name"))
        .collect()
}

/// `call_entry` events as `(function, depth)`, in entry order.
fn call_tree(doc: &Value) -> Vec<(String, u64)> {
    events(doc, "call_entry")
        .iter()
        .map(|c| {
            (
                c["function"].as_str().expect("function").to_string(),
                c["depth"].as_u64().expect("depth"),
            )
        })
        .collect()
}

/// The `call_entry` events of `function`, in entry order.
fn calls_of<'a>(doc: &'a Value, function: &str) -> Vec<&'a Value> {
    events(doc, "call_entry")
        .into_iter()
        .filter(|c| c["function"] == function)
        .collect()
}

/// The return value of the call with `call_key`.
fn return_of<'a>(doc: &'a Value, call: &Value) -> &'a Value {
    let exit = events(doc, "call_exit")
        .into_iter()
        .find(|e| e["call_key"] == call["call_key"])
        .unwrap_or_else(|| panic!("no call_exit for {call}"));
    &exit["return_value"]
}

fn arg<'a>(call: &'a Value, name: &str) -> &'a Value {
    &call["args"]
        .as_array()
        .expect("args")
        .iter()
        .find(|a| a["varname"] == name)
        .unwrap_or_else(|| panic!("no argument {name} in {call}"))["value"]
}

fn assert_int(v: &Value, expected: i64) {
    assert_eq!(v["kind"], "Int", "expected Int({expected}), got {v}");
    assert_eq!(v["i"].as_i64(), Some(expected), "value {v}");
}

fn assert_bool(v: &Value, expected: bool) {
    assert_eq!(v["kind"], "Bool", "expected Bool({expected}), got {v}");
    assert_eq!(v["b"].as_bool(), Some(expected), "value {v}");
}

/// The integers of a `Sequence` of `Int`s.
fn ints(v: &Value) -> Vec<i64> {
    assert_eq!(v["kind"], "Sequence", "expected a Sequence, got {v}");
    v["elements"]
        .as_array()
        .expect("elements")
        .iter()
        .map(|e| {
            assert_eq!(e["kind"], "Int", "element {e}");
            e["i"].as_i64().expect("i")
        })
        .collect()
}

fn bytes(v: &Value) -> Vec<u8> {
    ints(v)
        .into_iter()
        .map(|i| u8::try_from(i).expect("byte"))
        .collect()
}

fn fields(v: &Value) -> &Vec<Value> {
    assert_eq!(v["kind"], "Struct", "expected a Struct, got {v}");
    v["field_values"].as_array().expect("field_values")
}

fn type_name(doc: &Value, type_id: &Value) -> String {
    let id = type_id.as_u64().expect("type_id") as usize;
    doc["types"][id].as_str().expect("type name").to_string()
}

/// A Move address as the recorder writes it: 64 lower-case hex digits.
fn assert_address(v: &Value, expected_hex: &str) {
    assert_eq!(v["kind"], "String", "expected an address String, got {v}");
    assert_eq!(
        v["text"].as_str(),
        Some(format!("{expected_hex:0>64}").as_str()),
        "{v}"
    );
}

/// Decode a `BigInt` value's base64 big-endian magnitude as decimal text.
fn bigint_decimal(v: &Value) -> String {
    assert_eq!(v["kind"], "BigInt", "expected a BigInt, got {v}");
    assert_eq!(v["negative"].as_bool(), Some(false), "{v}");
    let mut digits: Vec<u8> = vec![0]; // little-endian base-10
    for byte in base64_decode(v["b"].as_str().expect("b")) {
        let mut carry = byte as u32;
        for d in digits.iter_mut() {
            let x = *d as u32 * 256 + carry;
            *d = (x % 10) as u8;
            carry = x / 10;
        }
        while carry > 0 {
            digits.push((carry % 10) as u8);
            carry /= 10;
        }
    }
    while digits.len() > 1 && *digits.last().unwrap() == 0 {
        digits.pop();
    }
    digits.iter().rev().map(|d| (b'0' + d) as char).collect()
}

fn base64_decode(text: &str) -> Vec<u8> {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0);
    for c in text.bytes().filter(|&c| c != b'=') {
        let v = ALPHABET.iter().position(|&a| a == c).expect("base64 digit") as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The text of `line` (1-based) of `<package>/sources/<source>`.
fn source_line(package: &str, source: &str, line: u64) -> String {
    let text = std::fs::read_to_string(move_programs().join(package).join("sources").join(source))
        .expect("read fixture source");
    text.lines()
        .nth(line as usize - 1)
        .expect("line in range")
        .trim()
        .to_string()
}

/// The steps of `function`, as `(source text of the step's line, step)`.
fn steps_in<'a>(doc: &'a Value, package: &str, function: &str) -> Vec<(String, &'a Value)> {
    events(doc, "step")
        .into_iter()
        .filter(|s| s["function"] == function)
        .map(|s| {
            let file = s["path"]
                .as_str()
                .expect("path")
                .rsplit('/')
                .next()
                .unwrap()
                .to_string();
            (
                source_line(package, &file, s["line"].as_u64().expect("line")),
                s,
            )
        })
        .collect()
}

/// The value of `name` among a step's variables.
fn var<'a>(step: &'a Value, name: &str) -> &'a Value {
    step["vars"]
        .as_array()
        .expect("vars")
        .iter()
        .find(|v| v["varname"] == name)
        .unwrap_or_else(|| panic!("no variable {name} at step {step}"))
}

/// Every distinct value `name` takes across the recording's steps, in order.
fn var_history(doc: &Value, name: &str) -> Vec<Value> {
    let mut seen: Vec<Value> = Vec::new();
    for step in events(doc, "step") {
        for v in step["vars"].as_array().expect("vars") {
            if v["varname"] == name && seen.last() != Some(&v["value"]) {
                seen.push(v["value"].clone());
            }
        }
    }
    seen
}

/// Every call that opens also closes, and the counts agree with the header.
fn assert_balanced(doc: &Value) {
    let entries = events(doc, "call_entry").len();
    assert_eq!(
        events(doc, "call_exit").len(),
        entries,
        "unbalanced call_entry/call_exit"
    );
    assert_eq!(doc["counts"]["calls"].as_u64(), Some(entries as u64));
    assert_eq!(
        doc["counts"]["steps"].as_u64(),
        Some(events(doc, "step").len() as u64)
    );
}

// ===========================================================================
// The recordings are real
// ===========================================================================

/// Re-captures every construct fixture with `sui move test --trace` and
/// fails unless the committed traces and debug info are exactly what the
/// toolchain records for the fixture programs.
#[test]
fn test_construct_traces_are_captures_of_their_fixtures() {
    let _ = require_ct_print("test_construct_traces_are_captures_of_their_fixtures");
    require_sui("test_construct_traces_are_captures_of_their_fixtures");
    let output = Command::new("bash")
        .arg(move_programs().join("capture-construct-traces.sh"))
        .arg("--check")
        .output()
        .expect("run capture-construct-traces.sh");
    assert!(
        output.status.success(),
        "committed construct traces differ from a fresh capture:\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

// ===========================================================================
// Abilities, phantom types, generics
// ===========================================================================

/// `OnlyDrop` (drop only), `OnlyCopy` (copy only) and `HotPotato` (no
/// abilities), each in its own `#[test]`. The hot potato is consumed by
/// `consume`, whose `let HotPotato { value } = potato;` must surface the
/// unpacked field as the typed `u64` local `value`.
#[test]
fn test_abilities_test_via_ct_print_full() {
    const PKG: &str = "flow_test";
    const SRC: &str = "abilities_test.move";
    let name = "test_abilities_test_via_ct_print_full";

    let drop = record(name, PKG, "flow_test__abilities_test__test_only_drop", SRC);
    assert_balanced(&drop);
    assert_eq!(function_table(&drop), ["<toplevel>", "test_only_drop"]);
    let d = &var(
        steps_in(&drop, PKG, "test_only_drop")
            .last()
            .expect("steps")
            .1,
        "d",
    )["value"];
    assert_eq!(type_name(&drop, &d["type_id"]), "OnlyDrop");
    assert_int(&fields(d)[0], 11);

    let copy = record(name, PKG, "flow_test__abilities_test__test_only_copy", SRC);
    assert_balanced(&copy);
    assert_eq!(
        function_table(&copy),
        ["<toplevel>", "test_only_copy", "unpack_copy"]
    );
    let unpacks = calls_of(&copy, "unpack_copy");
    assert_eq!(
        unpacks.len(),
        2,
        "the original and its copy are both consumed"
    );
    for call in unpacks {
        let c = arg(call, "c");
        assert_eq!(type_name(&copy, &c["type_id"]), "OnlyCopy");
        assert_int(&fields(c)[0], 22);
        assert_int(return_of(&copy, call), 22);
    }

    let potato = record(name, PKG, "flow_test__abilities_test__test_hot_potato", SRC);
    assert_balanced(&potato);
    assert_eq!(
        call_tree(&potato),
        [
            ("<toplevel>".into(), 0),
            ("test_hot_potato".into(), 1),
            ("make_potato".into(), 2),
            ("consume".into(), 2),
        ]
    );
    let made = calls_of(&potato, "make_potato")[0];
    assert_int(arg(made, "value"), 33);
    let hot = return_of(&potato, made);
    assert_eq!(type_name(&potato, &hot["type_id"]), "HotPotato");
    assert_int(&fields(hot)[0], 33);
    let consume = calls_of(&potato, "consume")[0];
    assert_eq!(
        arg(consume, "potato"),
        hot,
        "the potato is moved into consume"
    );
    assert_int(return_of(&potato, consume), 33);
    let unpack = steps_in(&potato, PKG, "consume")
        .into_iter()
        .find(|(text, _)| text == "let HotPotato { value } = potato;")
        .expect("a step on the unpacking line");
    let value = var(unpack.1, "value");
    assert_eq!(value["type_name"], "u64");
    assert_int(&value["value"], 33);
}

/// `TypedCoin<USD>` and `TypedCoin<EUR>` have the same layout but are
/// different types: each instantiation gets its own type id.
#[test]
fn test_phantom_types_test_via_ct_print_full() {
    const PKG: &str = "flow_test";
    const SRC: &str = "phantom_types_test.move";
    let name = "test_phantom_types_test_via_ct_print_full";

    let both = record(
        name,
        PKG,
        "flow_test__phantom_types_test__test_phantom_types",
        SRC,
    );
    assert_balanced(&both);
    assert_eq!(
        function_table(&both),
        ["<toplevel>", "test_phantom_types", "mint", "burn"]
    );
    let mints = calls_of(&both, "mint");
    assert_eq!(mints.len(), 2);
    let usd = return_of(&both, mints[0]);
    let eur = return_of(&both, mints[1]);
    assert_eq!(type_name(&both, &usd["type_id"]), "TypedCoin<USD>");
    assert_eq!(type_name(&both, &eur["type_id"]), "TypedCoin<EUR>");
    assert_ne!(usd["type_id"], eur["type_id"]);
    assert_eq!(fields(usd), fields(eur), "identical payloads");
    let burns = calls_of(&both, "burn");
    assert_eq!(arg(burns[0], "c")["type_id"], usd["type_id"]);
    assert_eq!(arg(burns[1], "c")["type_id"], eur["type_id"]);

    for (trace, expected) in [
        (
            "flow_test__phantom_types_test__test_phantom_usd",
            "TypedCoin<USD>",
        ),
        (
            "flow_test__phantom_types_test__test_phantom_eur",
            "TypedCoin<EUR>",
        ),
    ] {
        let doc = record(name, PKG, trace, SRC);
        assert_balanced(&doc);
        let coin = return_of(&doc, calls_of(&doc, "mint")[0]);
        assert_eq!(type_name(&doc, &coin["type_id"]), expected);
        assert_int(&fields(coin)[0], 100);
        assert_int(return_of(&doc, calls_of(&doc, "burn")[0]), 100);
    }
}

/// `store_value<T: copy + drop + store>` instantiated at `u64` and `bool`
/// returns `Container<u64>` and `Container<bool>`, distinct types whose
/// field carries the inner type's id; `discard<T: drop>` consumes both.
#[test]
fn test_generic_constraints_test_via_ct_print_full() {
    let doc = record(
        "test_generic_constraints_test_via_ct_print_full",
        "flow_test",
        "flow_test__generic_constraints_test__test_generic_constraints",
        "generic_constraints_test.move",
    );
    assert_balanced(&doc);
    assert_eq!(
        function_table(&doc),
        [
            "<toplevel>",
            "test_generic_constraints",
            "store_value",
            "discard"
        ]
    );
    let stores = calls_of(&doc, "store_value");
    assert_eq!(stores.len(), 2);
    assert_int(arg(stores[0], "v"), 42);
    assert_bool(arg(stores[1], "v"), true);
    let cu = return_of(&doc, stores[0]);
    let cb = return_of(&doc, stores[1]);
    assert_eq!(type_name(&doc, &cu["type_id"]), "Container<u64>");
    assert_eq!(type_name(&doc, &cb["type_id"]), "Container<bool>");
    assert_ne!(cu["type_id"], cb["type_id"]);
    assert_eq!(type_name(&doc, &fields(cu)[0]["type_id"]), "u64");
    assert_eq!(type_name(&doc, &fields(cb)[0]["type_id"]), "bool");
    let discards = calls_of(&doc, "discard");
    assert_eq!(discards.len(), 2);
    assert_eq!(arg(discards[0], "_v"), cu);
    assert_eq!(arg(discards[1], "_v"), cb);
}

// ===========================================================================
// Sui objects: TxContext, object lifecycle, dynamic fields, module init
// ===========================================================================

/// `mint(ctx: &mut TxContext)` reads the sender and mints a fresh `UID`.
#[test]
fn test_tx_context_test_via_ct_print_full() {
    const NAME: &str = "test_tx_context_test_via_ct_print_full";
    let built = built_package(NAME, "flow_test");
    let doc = record_in(
        NAME,
        built.path(),
        "flow_test",
        "flow_test__tx_context_test__test_tx_context",
        "tx_context_test.move",
    );
    assert_balanced(&doc);
    assert_eq!(
        announcements(
            built.path(),
            "flow_test",
            "flow_test__tx_context_test__test_tx_context",
            "tx_context_test.move",
            "mint"
        ),
        [Some("public entry".to_string())]
    );
    let mint = calls_of(&doc, "mint");
    assert_eq!(mint.len(), 1);
    let ctx = arg(mint[0], "ctx");
    assert_eq!(ctx["kind"], "Reference", "{ctx}");
    assert_eq!(ctx["mutable"].as_bool(), Some(true));
    assert_eq!(
        type_name(&doc, &ctx["dereferenced"]["type_id"]),
        "TxContext"
    );

    let sender = calls_of(&doc, "tx_context::sender");
    assert_eq!(sender.len(), 1, "one sender() call from mint");
    assert_address(return_of(&doc, sender[0]), "0");

    let new = calls_of(&doc, "object::new");
    assert_eq!(new.len(), 1, "one object::new call from mint");
    let uid = return_of(&doc, new[0]);
    assert_eq!(type_name(&doc, &uid["type_id"]), "UID");
    let id = &fields(uid)[0];
    assert_eq!(type_name(&doc, &id["type_id"]), "ID");
    assert_address(
        &fields(id)[0],
        "381dd9078c322a4663c392761a0211b527c127b29583851217f948d62131f409",
    );
}

/// `object::new`, `transfer::transfer` and `transfer::share_object` are
/// three distinguishable calls carrying the object and the recipient.
#[test]
fn test_object_lifecycle_test_via_ct_print_full() {
    let doc = record(
        "test_object_lifecycle_test_via_ct_print_full",
        "flow_test",
        "flow_test__object_lifecycle_test__test_object_lifecycle",
        "object_lifecycle_test.move",
    );
    assert_balanced(&doc);
    let at_test_level: Vec<String> = call_tree(&doc)
        .into_iter()
        .filter(|(_, depth)| *depth == 2)
        .map(|(f, _)| f)
        .collect();
    assert_eq!(
        at_test_level,
        [
            "tx_context::dummy",
            "object::new",
            "transfer::transfer",
            "object::new",
            "transfer::share_object"
        ]
    );
    let functions = function_table(&doc);
    assert_eq!(
        functions.iter().filter(|f| **f == "object::new").count(),
        1,
        "{functions:?}"
    );
    assert!(
        functions.contains(&"tx_context::new"),
        "tx_context::new must not share object::new's entry: {functions:?}"
    );

    let news = calls_of(&doc, "object::new");
    let first_uid = return_of(&doc, news[0]);
    let second_uid = return_of(&doc, news[1]);
    assert_ne!(first_uid, second_uid, "each object gets a fresh UID");

    let transfer = calls_of(&doc, "transfer::transfer")[0];
    let sword = arg(transfer, "arg0");
    assert_eq!(type_name(&doc, &sword["type_id"]), "Sword");
    assert_eq!(&fields(sword)[0], first_uid);
    assert_int(&fields(sword)[1], 7);
    assert_address(arg(transfer, "arg1"), "b0b");

    let share = calls_of(&doc, "transfer::share_object")[0];
    let other = arg(share, "arg0");
    assert_eq!(&fields(other)[0], second_uid);
    assert_int(&fields(other)[1], 9);
}

/// `dynamic_field::add` / `borrow` / `remove` with a `vector<u8>` key.
#[test]
fn test_dynamic_field_test_via_ct_print_full() {
    let doc = record(
        "test_dynamic_field_test_via_ct_print_full",
        "flow_test",
        "flow_test__dynamic_field_test__test_dynamic_field",
        "dynamic_field_test.move",
    );
    assert_balanced(&doc);
    let key = b"key1".to_vec();

    let add = calls_of(&doc, "dynamic_field::add");
    assert_eq!(add.len(), 1);
    let parent_uid = arg(add[0], "arg0");
    assert_eq!(parent_uid["kind"], "Reference");
    assert_eq!(parent_uid["mutable"].as_bool(), Some(true));
    assert_eq!(
        type_name(&doc, &parent_uid["dereferenced"]["type_id"]),
        "UID"
    );
    assert_eq!(bytes(arg(add[0], "arg1")), key);
    assert_int(arg(add[0], "arg2"), 42);
    assert_eq!(return_of(&doc, add[0])["kind"], "Void");

    let borrow = calls_of(&doc, "dynamic_field::borrow");
    assert_eq!(borrow.len(), 1);
    assert_eq!(arg(borrow[0], "arg0")["mutable"].as_bool(), Some(false));
    assert_eq!(bytes(arg(borrow[0], "arg1")), key);
    let borrowed = return_of(&doc, borrow[0]);
    assert_eq!(borrowed["kind"], "Reference", "{borrowed}");
    assert_int(&borrowed["dereferenced"], 42);

    let remove = calls_of(&doc, "dynamic_field::remove");
    assert_eq!(remove.len(), 1);
    assert_eq!(bytes(arg(remove[0], "arg1")), key);
    assert_int(return_of(&doc, remove[0]), 42);
}

/// The one-time initialiser `fun init(ctx: &mut TxContext)` (private, not
/// a test) runs as a frame of its own: it is in the function table, it
/// receives the context by `&mut`, and the object it creates is
/// transferred to the sender.
#[test]
fn test_module_init_test_via_ct_print_full() {
    const NAME: &str = "test_module_init_test_via_ct_print_full";
    let built = built_package(NAME, "flow_test");
    let doc = record_in(
        NAME,
        built.path(),
        "flow_test",
        "flow_test__module_init_test__test_module_init",
        "module_init_test.move",
    );
    assert_balanced(&doc);
    // `init` is announced as Sui's module initializer; the test that calls
    // it is a plain private function and is not announced.
    assert_eq!(
        announcements(
            built.path(),
            "flow_test",
            "flow_test__module_init_test__test_module_init",
            "module_init_test.move",
            "init"
        ),
        [Some("private init".to_string())]
    );
    assert_eq!(
        announcements(
            built.path(),
            "flow_test",
            "flow_test__module_init_test__test_module_init",
            "module_init_test.move",
            "test_module_init"
        ),
        [None]
    );
    assert!(function_table(&doc).contains(&"init"));
    let init = calls_of(&doc, "init");
    assert_eq!(init.len(), 1);
    assert_eq!(init[0]["depth"].as_u64(), Some(2));
    let ctx = arg(init[0], "ctx");
    assert_eq!(ctx["mutable"].as_bool(), Some(true));
    assert_eq!(
        type_name(&doc, &ctx["dereferenced"]["type_id"]),
        "TxContext"
    );
    let inside: Vec<String> = call_tree(&doc)
        .into_iter()
        .skip_while(|(f, _)| f != "init")
        .skip(1)
        .take_while(|(_, depth)| *depth > 2)
        .filter(|(_, depth)| *depth == 3)
        .map(|(f, _)| f)
        .collect();
    assert_eq!(
        inside,
        ["object::new", "tx_context::sender", "transfer::transfer"]
    );
    let bootstrap = arg(calls_of(&doc, "transfer::transfer")[0], "arg0");
    assert_eq!(type_name(&doc, &bootstrap["type_id"]), "Bootstrap");
    let steps = steps_in(&doc, "flow_test", "init");
    assert!(
        steps
            .iter()
            .any(|(text, _)| text.starts_with("let bs = Bootstrap")),
        "init's body is stepped through: {:?}",
        steps.iter().map(|(t, _)| t).collect::<Vec<_>>()
    );
}

// ===========================================================================
// Enums, Option, vectors, strings
// ===========================================================================

fn variant_recording(test_name: &str) -> Value {
    record(
        test_name,
        "flow_test",
        "flow_test__variant_constructors_test__test_variant_constructors",
        "variant_constructors_test.move",
    )
}

/// Every `Status` value the recording carries is a typed `Variant` naming
/// its arm, never the printed-text fallback.
#[test]
fn test_variant_constructors_test_uses_variant_value_record() {
    let doc = variant_recording("test_variant_constructors_test_uses_variant_value_record");
    let mut seen = Vec::new();
    for call in calls_of(&doc, "describe") {
        let s = arg(call, "s");
        assert_eq!(s["kind"], "Variant", "{s}");
        assert_eq!(type_name(&doc, &s["type_id"]), "Status");
        assert_eq!(s["contents"]["kind"], "Struct", "{s}");
        seen.push(
            s["discriminator"]
                .as_str()
                .expect("discriminator")
                .to_string(),
        );
    }
    assert_eq!(
        seen,
        ["Status::Pending", "Status::Active", "Status::Failed"]
    );
    for step in events(&doc, "step") {
        for v in step["vars"].as_array().expect("vars") {
            if v["type_name"] == "Status" {
                assert_eq!(v["value"]["kind"], "Variant", "{v}");
            }
        }
    }
}

/// `describe` matches each arm of `Status { Pending, Active(u64),
/// Failed(vector<u8>) }`; the arm payloads and results are exact.
#[test]
fn test_variant_constructors_test_via_ct_print_full() {
    let doc = variant_recording("test_variant_constructors_test_via_ct_print_full");
    assert_balanced(&doc);
    assert_eq!(
        function_table(&doc),
        ["<toplevel>", "test_variant_constructors", "describe"]
    );
    let describes = calls_of(&doc, "describe");
    assert_eq!(describes.len(), 3);
    let payloads: Vec<&Vec<Value>> = describes
        .iter()
        .map(|c| fields(&arg(c, "s")["contents"]))
        .collect();
    assert!(payloads[0].is_empty(), "Pending has no payload");
    assert_eq!(payloads[1].len(), 1);
    assert_int(&payloads[1][0], 5);
    assert_eq!(payloads[2].len(), 1);
    assert_eq!(bytes(&payloads[2][0]), b"oops");
    let results: Vec<Vec<u8>> = describes
        .iter()
        .map(|c| bytes(return_of(&doc, c)))
        .collect();
    assert_eq!(
        results,
        [b"pending".to_vec(), b"active".to_vec(), b"oops".to_vec()]
    );
    // Each arm's body is stepped on its own source line.
    let lines: Vec<String> = steps_in(&doc, "flow_test", "describe")
        .into_iter()
        .map(|(text, _)| text)
        .collect();
    for arm in [
        "Status::Pending => b\"pending\",",
        "Status::Active(_) => b\"active\",",
        "Status::Failed(reason) => reason,",
    ] {
        assert!(
            lines.iter().any(|l| l == arm),
            "no step on `{arm}`: {lines:?}"
        );
    }
}

/// `option::some` / `none` / `is_some` / `is_none` / `borrow` / `extract`
/// / `destroy_some`. Sui's `Option<T>` is the struct `{ vec: vector<T> }`,
/// so a value is a `Struct` whose one field holds zero or one element;
/// `borrow` returns a reference to the element itself.
#[test]
fn test_option_test_via_ct_print_full() {
    let doc = record(
        "test_option_test_via_ct_print_full",
        "flow_test",
        "flow_test__option_test__test_option",
        "option_test.move",
    );
    assert_balanced(&doc);
    let some = return_of(&doc, calls_of(&doc, "option::some")[0]);
    assert_eq!(type_name(&doc, &some["type_id"]), "Option<u64>");
    assert_eq!(ints(&fields(some)[0]), [42]);
    let none = return_of(&doc, calls_of(&doc, "option::none")[0]);
    assert_eq!(none["type_id"], some["type_id"]);
    assert_eq!(ints(&fields(none)[0]), Vec::<i64>::new());

    let is_some: Vec<bool> = calls_of(&doc, "option::is_some")
        .iter()
        .map(|c| return_of(&doc, c)["b"].as_bool().expect("bool"))
        .collect();
    assert_eq!(is_some, [true, true, true, true]);
    assert_bool(return_of(&doc, calls_of(&doc, "option::is_none")[0]), true);

    let borrow = calls_of(&doc, "option::borrow");
    assert_eq!(borrow.len(), 1);
    assert_eq!(arg(borrow[0], "arg0")["dereferenced"], *some);
    let element = return_of(&doc, borrow[0]);
    assert_eq!(element["kind"], "Reference", "{element}");
    assert_eq!(element["mutable"].as_bool(), Some(false));
    assert_int(&element["dereferenced"], 42);

    assert_int(return_of(&doc, calls_of(&doc, "option::extract")[0]), 42);
    let destroy = calls_of(&doc, "option::destroy_some")[0];
    assert_eq!(ints(&fields(arg(destroy, "arg0"))[0]), [7]);
    assert_int(return_of(&doc, destroy), 7);
    assert_eq!(
        calls_of(&doc, "option::destroy_none").len(),
        1,
        "the empty option is destroyed"
    );
}

/// `swap_remove`, `pop_back`, `contains`, `reverse`, `append`,
/// `index_of`, `borrow_mut`: the vector's contents after each mutation.
#[test]
fn test_vector_operations_test_via_ct_print_full() {
    let doc = record(
        "test_vector_operations_test_via_ct_print_full",
        "flow_test",
        "flow_test__vector_operations_test__test_vector_operations",
        "vector_operations_test.move",
    );
    assert_balanced(&doc);
    // `pop_back` and `borrow_mut` compile to the `VecPopBack` and
    // `VecMutBorrow` instructions; the others are Move functions.
    assert_eq!(
        call_tree(&doc)
            .into_iter()
            .filter(|(_, d)| *d == 2)
            .map(|(f, _)| f)
            .collect::<Vec<_>>(),
        [
            "vector::swap_remove",
            "vector::contains",
            "vector::reverse",
            "vector::append",
            "vector::index_of"
        ]
    );
    let swap = calls_of(&doc, "vector::swap_remove")[0];
    assert_eq!(ints(&arg(swap, "arg0")["dereferenced"]), [10, 20, 30, 40]);
    assert_int(arg(swap, "arg1"), 1);
    assert_int(return_of(&doc, swap), 20);
    let contains = calls_of(&doc, "vector::contains")[0];
    assert_eq!(ints(&arg(contains, "arg0")["dereferenced"]), [10, 40]);
    assert_int(&arg(contains, "arg1")["dereferenced"], 40);
    assert_bool(return_of(&doc, contains), true);
    let index_of = calls_of(&doc, "vector::index_of")[0];
    assert_eq!(ints(&arg(index_of, "arg0")["dereferenced"]), [40, 10, 7, 8]);
    let found = return_of(&doc, index_of);
    assert_eq!(found["kind"], "Tuple", "{found}");
    assert_bool(&found["elements"][0], true);
    assert_int(&found["elements"][1], 2);

    // `v` after each mutation.  `swap_remove` swaps the removed element
    // to the back and pops it; `VEC_POP_BACK` carries only the vector
    // before the pop, so the recorder writes the vector without its last
    // element.  `append` pushes the other vector's elements one at a time.
    let history: Vec<Vec<i64>> = var_history(&doc, "v").iter().map(ints).collect();
    assert_eq!(
        history,
        [
            vec![10, 20, 30, 40],
            vec![10, 40, 30, 20],
            vec![10, 40, 30],
            vec![10, 40],
            vec![40, 10],
            vec![40, 10, 7],
            vec![40, 10, 7, 8],
            vec![100, 10, 7, 8],
        ],
        "v after each mutation"
    );
}

/// `string::utf8`, `append`, `sub_string`, `length`: a `String` is the
/// struct `{ bytes: vector<u8> }`, and its text is recoverable from the
/// bytes.
#[test]
fn test_string_test_via_ct_print_full() {
    let doc = record(
        "test_string_test_via_ct_print_full",
        "flow_test",
        "flow_test__string_test__test_string",
        "string_test.move",
    );
    assert_balanced(&doc);
    let text = |v: &Value| -> String {
        assert_eq!(type_name(&doc, &v["type_id"]), "String");
        String::from_utf8(bytes(&fields(v)[0])).expect("utf-8")
    };
    let made: Vec<String> = calls_of(&doc, "string::utf8")
        .iter()
        .filter(|c| c["depth"].as_u64() == Some(2))
        .map(|c| text(return_of(&doc, c)))
        .collect();
    assert_eq!(made, ["hello", " world", "hello"]);
    let append = calls_of(&doc, "string::append")
        .into_iter()
        .find(|c| c["depth"].as_u64() == Some(2))
        .expect("append from the test");
    assert_eq!(text(&arg(append, "arg0")["dereferenced"]), "hello");
    assert_eq!(text(arg(append, "arg1")), " world");
    let sub = calls_of(&doc, "string::sub_string")[0];
    assert_eq!(text(&arg(sub, "arg0")["dereferenced"]), "hello world");
    assert_int(arg(sub, "arg1"), 0);
    assert_int(arg(sub, "arg2"), 5);
    assert_eq!(text(return_of(&doc, sub)), "hello");
    let length = calls_of(&doc, "string::length")[0];
    assert_int(return_of(&doc, length), 11);
    // `string::append` writes through `&mut s` one byte at a time
    // (`vector::append` pushes each byte), so every intermediate value is
    // in the recording.
    let history: Vec<String> = var_history(&doc, "s").iter().map(text).collect();
    assert_eq!(
        history,
        [
            "hello",
            "hello ",
            "hello w",
            "hello wo",
            "hello wor",
            "hello worl",
            "hello world"
        ]
    );
}

// ===========================================================================
// Natives, hashes, events
// ===========================================================================

/// `bcs::to_bytes(&Point { x: 3, y: 4 })`, then `hash::sha2_256` and
/// `hash::sha3_256` of the bytes: native calls whose inputs and outputs
/// are exact byte vectors. The digests are checked against independent
/// implementations.
#[test]
fn test_hash_builtins_test_via_ct_print_full() {
    use sha2::Digest;
    let doc = record(
        "test_hash_builtins_test_via_ct_print_full",
        "flow_test",
        "flow_test__hash_builtins_test__test_hash_builtins",
        "hash_builtins_test.move",
    );
    assert_balanced(&doc);
    assert_eq!(
        function_table(&doc),
        [
            "<toplevel>",
            "test_hash_builtins",
            "0x1::bcs::to_bytes",
            "0x2::bcs::to_bytes",
            "hash::sha2_256",
            "hash::sha3_256"
        ]
    );
    // `std::bcs::to_bytes` (0x1) and `sui::bcs::to_bytes` (0x2) share
    // their module and function name, so both are named by their full id,
    // whichever the trace enters first.  The Sui one calls the std one.
    let test_fn = calls_of(&doc, "test_hash_builtins")[0];
    let std_calls = calls_of(&doc, "0x1::bcs::to_bytes");
    let sui_calls = calls_of(&doc, "0x2::bcs::to_bytes");
    assert_eq!((std_calls.len(), sui_calls.len()), (2, 1));
    assert_eq!(sui_calls[0]["parent_call_key"], test_fn["call_key"]);
    let parents: Vec<&Value> = std_calls.iter().map(|c| &c["parent_call_key"]).collect();
    assert_eq!(parents, [&test_fn["call_key"], &sui_calls[0]["call_key"]]);
    // `std::bcs::to_bytes` and the hashes are natives; Sui's
    // `bcs::to_bytes` is Move code.
    assert_eq!(
        announcements(
            &move_programs().join("flow_test"),
            "flow_test",
            "flow_test__hash_builtins_test__test_hash_builtins",
            "hash_builtins_test.move",
            "0x1::bcs::to_bytes"
        ),
        [Some("native".to_string()), Some("native".to_string())]
    );
    assert_eq!(
        announcements(
            &move_programs().join("flow_test"),
            "flow_test",
            "flow_test__hash_builtins_test__test_hash_builtins",
            "hash_builtins_test.move",
            "0x2::bcs::to_bytes"
        ),
        [None]
    );
    for native in ["hash::sha2_256", "hash::sha3_256"] {
        assert_eq!(
            announcements(
                &move_programs().join("flow_test"),
                "flow_test",
                "flow_test__hash_builtins_test__test_hash_builtins",
                "hash_builtins_test.move",
                native
            ),
            [Some("native".to_string())]
        );
    }
    let framed = calls_of(&doc, "0x2::bcs::to_bytes")[0];
    let to_bytes = calls_of(&doc, "0x1::bcs::to_bytes")[0];
    assert_eq!(return_of(&doc, framed), return_of(&doc, to_bytes));
    let point = &arg(to_bytes, "arg0")["dereferenced"];
    assert_eq!(type_name(&doc, &point["type_id"]), "Point");
    assert_int(&fields(point)[0], 3);
    assert_int(&fields(point)[1], 4);
    let encoded = bytes(return_of(&doc, to_bytes));
    assert_eq!(encoded, [3, 0, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0]);

    let sha2 = calls_of(&doc, "hash::sha2_256")[0];
    assert_eq!(bytes(arg(sha2, "arg0")), encoded);
    let sha2_digest = bytes(return_of(&doc, sha2));
    assert_eq!(sha2_digest, sha2::Sha256::digest(&encoded).to_vec());

    let sha3 = calls_of(&doc, "hash::sha3_256")[0];
    assert_eq!(bytes(arg(sha3, "arg0")), encoded);
    // SHA3-256 of the 16 bytes above (Python's hashlib.sha3_256).
    assert_eq!(
        hex(&bytes(return_of(&doc, sha3))),
        "706654ea72e79e0da3d2decf445969a387f7684685204cd5298cf5d0da0fe717"
    );
}

/// `vector::length` is a `native fun`, but the compiler lowers it to the
/// `VecLen` instruction, so it is no call at all; `hash::sha2_256` is a
/// native the VM calls. A native has no Move body: its call has inputs
/// and an output, and the only step it owns is its call site.
#[test]
fn test_native_fun_test_via_ct_print_full() {
    const PKG: &str = "flow_test";
    let doc = record(
        "test_native_fun_test_via_ct_print_full",
        PKG,
        "flow_test__native_fun_test__test_native_fun",
        "native_fun_test.move",
    );
    assert_balanced(&doc);
    // The frame says the callee is native; the call is announced so.
    // (No build tree here, so no visibility.)
    assert_eq!(
        announcements(
            &move_programs().join(PKG),
            PKG,
            "flow_test__native_fun_test__test_native_fun",
            "native_fun_test.move",
            "hash::sha2_256"
        ),
        [Some("native".to_string())]
    );
    assert_eq!(
        announcements(
            &move_programs().join(PKG),
            PKG,
            "flow_test__native_fun_test__test_native_fun",
            "native_fun_test.move",
            "test_native_fun"
        ),
        [None]
    );
    assert_eq!(
        function_table(&doc),
        ["<toplevel>", "test_native_fun", "hash::sha2_256"]
    );
    let n_step = steps_in(&doc, PKG, "test_native_fun")
        .into_iter()
        .find(|(text, _)| text == "let n = vector::length(&v);")
        .expect("a step on the vector::length line");
    assert_int(&var(n_step.1, "n")["value"], 5);

    let sha2 = calls_of(&doc, "hash::sha2_256");
    assert_eq!(sha2.len(), 1);
    assert_eq!(bytes(arg(sha2[0], "arg0")), b"abcde");
    assert_eq!(
        hex(&bytes(return_of(&doc, sha2[0]))),
        "36bbe50ed96841d10443bcb670d6554f0a34b761be67ec9c4a8ad2c0c44ca42c"
    );
    assert_eq!(
        sha2[0]["entry_step"], sha2[0]["exit_step"],
        "no step inside the native"
    );
    let owned = steps_in(&doc, PKG, "hash::sha2_256");
    assert_eq!(owned.len(), 1, "only the call site");
    assert_eq!(owned[0].0, "let digest = std::hash::sha2_256(v);");
}

/// `sui::event::emit(MyEvent { sender, amount })` surfaces as a
/// `MoveEvent` io event carrying the typed payload.
#[test]
fn test_event_emit_test_via_ct_print_full() {
    let doc = record(
        "test_event_emit_test_via_ct_print_full",
        "flow_test",
        "flow_test__event_emit_test__test_event_emit",
        "event_emit_test.move",
    );
    assert_balanced(&doc);
    let emit = calls_of(&doc, "event::emit");
    assert_eq!(emit.len(), 1);
    let ev = arg(emit[0], "arg0");
    assert_eq!(type_name(&doc, &ev["type_id"]), "MyEvent");
    assert_address(&fields(ev)[0], "0");
    assert_int(&fields(ev)[1], 1000);

    // Besides the event, the only io events are the `native` announcements
    // of the natives the test calls (`event::emit` among them).
    let all_io = events(&doc, "io");
    let (io, others): (Vec<&Value>, Vec<&Value>) =
        all_io.iter().partition(|e| e["metadata"] == "MoveEvent");
    assert!(
        others
            .iter()
            .all(|e| e["metadata"] == "MoveCallVisibility" && e["text"] == "native"),
        "{others:?}"
    );
    assert_eq!(io.len(), 1, "{all_io:?}");
    assert_eq!(io[0]["io_kind"], "TraceLogEvent");
    assert_eq!(io[0]["metadata"], "MoveEvent");
    let payload: Value =
        serde_json::from_str(io[0]["text"].as_str().expect("text")).expect("JSON payload");
    assert_eq!(
        payload,
        serde_json::json!({
            "struct": "MyEvent",
            "fields": {
                "sender": "0000000000000000000000000000000000000000000000000000000000000000",
                "amount": 1000
            }
        })
    );
}

// ===========================================================================
// Visibility, modules, addresses, integers
// ===========================================================================

/// `auth::query` calls `secrets::reveal` across a `friend` boundary; the
/// callee keeps its module-qualified name and is stepped in its own module.
#[test]
fn test_friend_visibility_test_via_ct_print_full() {
    const PKG: &str = "friend_visibility";
    const NAME: &str = "test_friend_visibility_test_via_ct_print_full";
    let built = built_package(NAME, PKG);
    let doc = record_in(
        NAME,
        built.path(),
        PKG,
        "flow_test__auth__test_friend_visibility",
        "friend_visibility_test.move",
    );
    assert_balanced(&doc);
    // The visibility each call's compiled function has.
    assert_eq!(
        announcements(
            built.path(),
            PKG,
            "flow_test__auth__test_friend_visibility",
            "friend_visibility_test.move",
            "query"
        ),
        [Some("public".to_string())]
    );
    assert_eq!(
        announcements(
            built.path(),
            PKG,
            "flow_test__auth__test_friend_visibility",
            "friend_visibility_test.move",
            "secrets::reveal"
        ),
        [Some("friend".to_string())]
    );
    assert_eq!(
        announcements(
            built.path(),
            PKG,
            "flow_test__auth__test_friend_visibility",
            "friend_visibility_test.move",
            "test_friend_visibility"
        ),
        [None]
    );
    assert_eq!(
        call_tree(&doc),
        [
            ("<toplevel>".into(), 0),
            ("test_friend_visibility".into(), 1),
            ("query".into(), 2),
            ("secrets::reveal".into(), 3),
        ]
    );
    let reveal = calls_of(&doc, "secrets::reveal")[0];
    assert_int(return_of(&doc, reveal), 42);
    assert_int(return_of(&doc, calls_of(&doc, "query")[0]), 42);
    let in_reveal: Vec<String> = steps_in(&doc, PKG, "secrets::reveal")
        .into_iter()
        .map(|(t, _)| t)
        .collect();
    assert_eq!(in_reveal, ["42"]);
    let in_query: Vec<String> = steps_in(&doc, PKG, "query")
        .into_iter()
        .map(|(t, _)| t)
        .collect();
    assert!(
        in_query.contains(&"secrets::reveal()".to_string()),
        "{in_query:?}"
    );
}

/// A `public(package)` function of `pkg_lib` called from `pkg_app`.
#[test]
fn test_public_package_test_via_ct_print_full() {
    const PKG: &str = "flow_test";
    const NAME: &str = "test_public_package_test_via_ct_print_full";
    let built = built_package(NAME, PKG);
    let doc = record_in(
        NAME,
        built.path(),
        PKG,
        "flow_test__pkg_app__test_public_package",
        "public_package_test.move",
    );
    assert_balanced(&doc);
    // Sui compiles `public(package)` to friend visibility.
    assert_eq!(
        announcements(
            built.path(),
            PKG,
            "flow_test__pkg_app__test_public_package",
            "public_package_test.move",
            "pkg_lib::helper"
        ),
        [Some("friend".to_string())]
    );
    assert_eq!(
        announcements(
            built.path(),
            PKG,
            "flow_test__pkg_app__test_public_package",
            "public_package_test.move",
            "call_helper"
        ),
        [Some("public".to_string())]
    );
    assert_eq!(
        call_tree(&doc),
        [
            ("<toplevel>".into(), 0),
            ("test_public_package".into(), 1),
            ("call_helper".into(), 2),
            ("pkg_lib::helper".into(), 3),
        ]
    );
    assert_int(return_of(&doc, calls_of(&doc, "pkg_lib::helper")[0]), 7);
    let in_helper: Vec<String> = steps_in(&doc, PKG, "pkg_lib::helper")
        .into_iter()
        .map(|(t, _)| t)
        .collect();
    assert_eq!(in_helper, ["public(package) fun helper(): u64 { 7 }"]);
    // The recording's entry step (owned by `<toplevel>`, which the
    // converter seeds with the first instruction's line) is the call
    // line; the test function's own step is the `assert!` after it.
    let entry: Vec<String> = steps_in(&doc, PKG, "<toplevel>")
        .into_iter()
        .map(|(t, _)| t)
        .collect();
    assert_eq!(entry, ["let v = call_helper();"]);
    let in_test: Vec<String> = steps_in(&doc, PKG, "test_public_package")
        .into_iter()
        .map(|(t, _)| t)
        .collect();
    assert_eq!(in_test, ["assert!(v == 7, 0);"]);
}

/// `@0x1cafe`, `@flow_test` (0x0 in Move.toml) and `@std` (0x1), each
/// with all 32 bytes, as the recorder writes addresses: 64 hex digits.
#[test]
fn test_address_literals_test_via_ct_print_full() {
    let doc = record(
        "test_address_literals_test_via_ct_print_full",
        "flow_test",
        "flow_test__address_literals_test__test_address_literals",
        "address_literals_test.move",
    );
    assert_balanced(&doc);
    assert_eq!(
        function_table(&doc),
        ["<toplevel>", "test_address_literals", "id_addr"]
    );
    let ids = calls_of(&doc, "id_addr");
    assert_eq!(ids.len(), 3);
    for (call, expected) in ids.iter().zip(["1cafe", "0", "1"]) {
        let a = arg(call, "a");
        assert_eq!(type_name(&doc, &a["type_id"]), "address");
        assert_address(a, expected);
        assert_eq!(return_of(&doc, call), a);
    }
}

/// Three `#[test]` functions in one module are three traces, and each
/// converts on its own: its function table holds only what that test ran.
#[test]
fn test_multi_test_module_test_per_test_isolation() {
    let traces_dir = move_programs().join("flow_test/traces");
    let mut traces: Vec<String> = std::fs::read_dir(&traces_dir)
        .expect("traces dir")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("flow_test__multi_test_module_test__"))
        .collect();
    traces.sort();
    assert_eq!(
        traces,
        [
            "flow_test__multi_test_module_test__test_add.json.zst",
            "flow_test__multi_test_module_test__test_double.json.zst",
            "flow_test__multi_test_module_test__test_square.json.zst",
        ],
        "one trace per #[test]"
    );
    let expected: [(&str, &[&str], i64); 3] = [
        ("test_add", &["<toplevel>", "test_add", "add"], 5),
        (
            "test_double",
            &["<toplevel>", "test_double", "double", "add"],
            8,
        ),
        ("test_square", &["<toplevel>", "test_square", "square"], 36),
    ];
    for (test, functions, result) in expected {
        let doc = record(
            "test_multi_test_module_test_per_test_isolation",
            "flow_test",
            &format!("flow_test__multi_test_module_test__{test}"),
            "multi_test_module_test.move",
        );
        assert_balanced(&doc);
        assert_eq!(function_table(&doc), functions, "{test}");
        let helper = call_tree(&doc)[2].0.clone();
        assert_int(return_of(&doc, calls_of(&doc, &helper)[0]), result);
    }
}

/// `u8` .. `u256`, each holding a value beyond the next smaller width's
/// signed range: `Int` while the value fits in an i64, `BigInt` with the
/// exact magnitude beyond that.
#[test]
fn test_wide_integer_test_via_ct_print_full() {
    let doc = record(
        "test_wide_integer_test_via_ct_print_full",
        "flow_test",
        "flow_test__wide_integer_test__test_wide_integer",
        "wide_integer_test.move",
    );
    assert_balanced(&doc);
    assert_eq!(
        function_table(&doc),
        ["<toplevel>", "test_wide_integer", "u64_boundary", "widths"]
    );
    // A u64 is an `Int` up to i64::MAX and a `BigInt` from 2^63 on.
    let boundary = calls_of(&doc, "u64_boundary")[0];
    let fits = arg(boundary, "fits");
    assert_eq!(type_name(&doc, &fits["type_id"]), "u64");
    assert_int(fits, i64::MAX);
    let beyond = arg(boundary, "beyond");
    assert_eq!(type_name(&doc, &beyond["type_id"]), "u64");
    assert_eq!(bigint_decimal(beyond), "9223372036854775808");
    assert_bool(return_of(&doc, boundary), true);
    let widths = calls_of(&doc, "widths")[0];
    let expect_int = [
        ("a", "u8", 200i64),
        ("b", "u16", 40_000),
        ("c", "u32", 3_000_000_000),
    ];
    for (name, ty, value) in expect_int {
        let v = arg(widths, name);
        assert_eq!(type_name(&doc, &v["type_id"]), ty);
        assert_int(v, value);
    }
    let expect_big = [
        ("d", "u64", "10000000000000000000"),
        ("e", "u128", "85070591730234615865843651857942052864"),
        (
            "f",
            "u256",
            "57896044618658097711785492504343953926634992332820282019728792003956564819968",
        ),
    ];
    for (name, ty, value) in expect_big {
        let v = arg(widths, name);
        assert_eq!(type_name(&doc, &v["type_id"]), ty);
        assert_eq!(bigint_decimal(v), value, "{name}");
    }
    let total = return_of(&doc, widths);
    assert_eq!(type_name(&doc, &total["type_id"]), "u256");
    assert_eq!(
        bigint_decimal(total),
        "57896044618658097711785492504343953926720062924550516635604635655817506913032"
    );
}
