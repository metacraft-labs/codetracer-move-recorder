//! Per-program `ct print --full` coverage tests for the Move recorder.
//!
//! These tests follow the CodeTracer recorder test requirements:
//!
//! * Each test consumes one of the NDJSON traces shipped under
//!   `test-programs/move/flow_test/traces/`. The `flow_test__flow_test__*`
//!   traces of `flow_test.move` are real `sui move test --trace` captures
//!   (the recorder's normal entry point), except the three Aptos-shape
//!   ones (`test_resources`, `test_signer`, `test_table`), which are
//!   hand-written; see the note above those tests. The Move recorder is a
//!   converter: it accepts NDJSON `move-trace-format` v3 data and emits a
//!   CTFS bundle. The construct-coverage recordings and their tests are in
//!   `tests/test_construct_coverage.rs`. The end-to-end pipeline that runs
//!   `sui move test --trace` itself is exercised by
//!   `test_sui_integration::test_sui_move_trace_integration`.
//! * The produced `.ct` is piped through `ct-print --full --strip-paths`.
//!   `ct-print` is a required prerequisite: when it has not been built,
//!   every test here fails with a message saying how to build it (see
//!   `tests/common/prerequisites.rs`), rather than passing unchecked.
//! * Assertions are made on the **decoded JSON document** with EXACT
//!   counts (`assert_eq!(events.len(), N)` — never `>=`), EXACT
//!   ordering, and EXACT decoded values
//!   (`value["i"] == 42`, `value["kind"] == "Int"`).
//!
//! `ValueRecord` variants outside the expected set are rejected with
//! a hard error message asking the test author to extend the test
//! rather than weaken the assertion.
//!
//! Historical note: where the recorder's behaviour previously deviated
//! from what the Move semantics dictate (single merged step event for
//! the whole function body; struct/vector values surfacing as `Raw`
//! strings rather than typed `Struct`/`Sequence` `ValueRecord` variants;
//! `call_entry` events emitted in close-frame order; etc.), the
//! deviation used to be documented inline as `RECORDER BUG: ...` and
//! captured with a parallel pin.  The recorder + trace writer have
//! since been brought into spec alignment for the call-entry ordering,
//! the typed compound `ValueRecord` variants, the BigInt-for-u128
//! path, AND the source-level local naming (the recorder now reads
//! the Sui Move compiler's debug-info JSON sidecar at
//! `<package_root>/build/<PackageName>/debug_info/<Module>.json` and
//! substitutes source-level identifiers for the historical synthetic
//! `local_<N>` slot names — see `crate::move_debug_info`).  The one
//! remaining limitation — Sui Move compiler constant-folding +
//! dead-code-elimination dropping let-bindings whose values aren't
//! observed downstream (see `test_abort_via_ct_print_full` and
//! `test_boolean_and_integers_via_ct_print_full` for the per-fixture
//! pins documenting which source bindings survive) — is an upstream
//! compiler constraint, not a recorder bug.  Re-recording with a
//! Sui CLI built with DCE / constant-folding disabled would unblock
//! it; that CLI is not Nix-packaged in this workspace.
//!
//! Coverage matrix (universal checklist):
//!
//! | Category                | Test                                          |
//! |-------------------------|-----------------------------------------------|
//! | Control flow (if/while/loop/break/early-return) | `test_loops_*`, `test_fibonacci_*` |
//! | Function calls (≥3 deep)| `test_nested_calls_*`                         |
//! | Recursive / repeated    | `test_fibonacci_*` (5 calls, varied args)     |
//! | Tuple return            | `test_nested_calls_*` (compute_triple)        |
//! | Struct return           | `test_structs_*` (add_points -> Point)        |
//! | Void return             | every test_* (test entry returns Void)        |
//! | Abort / error path      | `test_abort_*` (asserts Error event)        |
//! | Collections (vector)    | `test_vectors_*`                              |
//! | Collections (struct)    | `test_structs_*`                              |
//! | Generics                | `test_generics_*`                             |
//! | References (& / &mut)   | `test_references_*`                           |
//! | Wider integers + bool   | `test_boolean_and_integers_*`                 |
//!
//! Concurrency: Move has no concurrency primitives.  Documented skip.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use codetracer_move_recorder::converter;
use codetracer_move_recorder::source_map::SourceMapResolver;
use common::prerequisites::require_ct_print;

// ===========================================================================
// Helpers
// ===========================================================================

/// Path to the `flow_test` Move source file.
fn flow_test_source() -> PathBuf {
    PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/test-programs/move/flow_test/sources/flow_test.move"
    ))
}

/// Path to one of the Aptos-shaped programs under
/// `test-programs/move/aptos_constructs/sources/`, which the hand-written
/// NDJSON of the Aptos-shape tests below is modelled on, so the converter
/// sees a `metadata.program` matching the program's stem.
fn aptos_construct_source(file_stem: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("test-programs/move/aptos_constructs/sources")
        .join(format!("{file_stem}.move"))
}

/// Path to a pre-captured NDJSON trace for the given `#[test]` function
/// inside the `flow_test::flow_test` Move module.
fn flow_test_trace_fixture(test_name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("test-programs/move/flow_test/traces")
        .join(format!("flow_test__flow_test__{test_name}.json.zst"))
}

/// Decompress a zstd-compressed trace fixture into raw NDJSON bytes.
fn read_decompressed_trace(zst_path: &Path) -> Vec<u8> {
    let zst_bytes = std::fs::read(zst_path)
        .unwrap_or_else(|e| panic!("failed to read trace fixture {}: {e}", zst_path.display()));
    let mut decoder = zstd::Decoder::new(zst_bytes.as_slice())
        .expect("zstd::Decoder::new should succeed on a valid .zst fixture");
    let mut decompressed = Vec::new();
    std::io::Read::read_to_end(&mut decoder, &mut decompressed)
        .expect("zstd decompression should succeed");
    decompressed
}

/// Convert one of the `flow_test` NDJSON fixtures through
/// `converter::convert_trace`, then run `ct-print --full --strip-paths`
/// on the produced `.ct` container and parse the resulting JSON.
///
/// Every failure is a hard panic.  A missing `ct-print` panics through
/// `require_ct_print` (the test cannot assert anything without it, so it
/// must not pass); decompression, conversion, a non-zero ct-print exit or
/// unparsable JSON indicate a recorder regression.
fn record_and_dump_full(test_name: &str, move_test: &str) -> (serde_json::Value, PathBuf) {
    record_and_dump_full_with_source(test_name, move_test, flow_test_source())
}

/// Variant of `record_and_dump_full` that lets the caller pin a specific
/// Move source file path (so `metadata.program` mirrors the source stem
/// and `paths` carries the right `.move` filename).  Used by the
/// Aptos-shape tests, whose programs live under
/// `test-programs/move/aptos_constructs/sources/`.
fn record_and_dump_full_with_source(
    test_name: &str,
    move_test: &str,
    source_path: PathBuf,
) -> (serde_json::Value, PathBuf) {
    let ct_print = require_ct_print(test_name);

    let trace_zst = flow_test_trace_fixture(move_test);
    let trace_bytes = read_decompressed_trace(&trace_zst);

    let tmp_dir = tempfile::TempDir::new().expect("tempdir");
    let out_dir = tmp_dir.path().join("ct-out");

    converter::convert_trace(
        &trace_bytes,
        &SourceMapResolver::empty(),
        &source_path,
        &out_dir,
    )
    .unwrap_or_else(|e| panic!("convert_trace failed for {move_test}: {e}"));

    let ct_files: Vec<_> = std::fs::read_dir(&out_dir)
        .expect("read out_dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "ct"))
        .collect();
    assert!(
        !ct_files.is_empty(),
        "expected a .ct container in {}",
        out_dir.display()
    );

    let output = Command::new(&ct_print)
        .args(["--full", "--strip-paths"])
        .arg(&ct_files[0])
        .output()
        .unwrap_or_else(|e| panic!("failed to spawn ct-print: {e}"));

    assert!(
        output.status.success(),
        "ct-print --full should succeed for {move_test}; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let doc: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("ct-print --full should emit valid JSON");

    drop(tmp_dir);
    (doc, source_path)
}

/// Decode the `call_entry` sequence as a vector of function names, in
/// emission order.
///
/// The Move recorder emits `register_call` at `OpenFrame` time and the
/// CTFS multi-stream writer materialises records in `call_key` (entry)
/// order, so the resulting `call_entry` sequence is the spec-correct
/// entry order — outermost (first opened) first, matching every other
/// recorder in the workspace.  Tests pin this entry order exactly.
fn observed_call_sequence(doc: &serde_json::Value) -> Vec<String> {
    doc["events"]
        .as_array()
        .expect("events array")
        .iter()
        .filter(|e| e["kind"] == "call_entry")
        .map(|e| {
            e["function"]
                .as_str()
                .expect("call_entry.function str")
                .to_string()
        })
        .collect()
}

/// Decode the `call_exit` sequence as `(function, return_value)` pairs
/// in emission order.
fn observed_exit_sequence(doc: &serde_json::Value) -> Vec<(String, serde_json::Value)> {
    doc["events"]
        .as_array()
        .expect("events array")
        .iter()
        .filter(|e| e["kind"] == "call_exit")
        .map(|e| {
            (
                e["function"].as_str().expect("function str").to_string(),
                e["return_value"].clone(),
            )
        })
        .collect()
}

/// Assert the two ordering rules an assembled event stream owes
/// `calls.dat`, derived from `children_keys` so they hold for every
/// fixture rather than only the ones with a hand-written name list
/// (trace-events.md, §"Assembling an event stream: storage order is not
/// event order"; conformance-testing.md, §"Assert names, not counts"):
///
/// 1. No `call_exit` may be emitted while a call in its subtree is
///    still open — a parent's exit is the last event of its subtree.
/// 2. Where the container does not otherwise distinguish them, exits
///    are ordered by `last_step_id` ascending, then `call_key`
///    descending.
///
/// Records routinely share a `last_step_id`: every frame still open
/// when a recording ends reports `step_count - 1`, and these fixtures
/// drive the converter with no source map at all, so every call in
/// them reports `0`. The tie-break is what decides the whole stream
/// here, which is exactly why it is asserted structurally.
fn assert_call_exit_order_conforms(doc: &serde_json::Value) {
    let events = doc["events"].as_array().expect("events array");

    let mut unclosed_children: std::collections::HashMap<u64, usize> =
        std::collections::HashMap::new();
    for ev in events {
        if ev["kind"] != "call_entry" {
            continue;
        }
        let key = ev["call_key"].as_u64().expect("call_entry.call_key");
        let children = ev["children"].as_array().map(|c| c.len()).unwrap_or(0);
        unclosed_children.insert(key, children);
    }

    let mut closed: std::collections::HashSet<u64> = std::collections::HashSet::new();
    let mut prev: Option<(u64, u64)> = None;
    for ev in events {
        if ev["kind"] != "call_exit" {
            continue;
        }
        let key = ev["call_key"].as_u64().expect("call_exit.call_key");
        let step = ev["exit_step"].as_u64().expect("call_exit.exit_step");

        let open_children = *unclosed_children
            .get(&key)
            .unwrap_or_else(|| panic!("call_exit for call_key {key} with no matching call_entry"));
        assert_eq!(
            open_children,
            0,
            "call_exit for `{}` (call_key {key}) was emitted while {open_children} \
             call(s) in its subtree were still open; a parent's exit is the last \
             event of its subtree",
            ev["function"].as_str().unwrap_or("<unnamed>")
        );

        if let Some((prev_key, prev_step)) = prev {
            assert!(
                (prev_step, std::cmp::Reverse(prev_key)) < (step, std::cmp::Reverse(key)),
                "call_exit events must run by exit_step ascending then call_key \
                 descending; got (step {prev_step}, key {prev_key}) before \
                 (step {step}, key {key})"
            );
        }
        prev = Some((key, step));

        closed.insert(key);
        for parent in events.iter().filter(|e| e["kind"] == "call_entry") {
            let has_child = parent["children"]
                .as_array()
                .is_some_and(|c| c.iter().any(|k| k.as_u64() == Some(key)));
            if has_child {
                let pk = parent["call_key"].as_u64().expect("call_entry.call_key");
                *unclosed_children.get_mut(&pk).expect("parent tracked") -= 1;
            }
        }
    }

    assert_eq!(
        closed.len(),
        unclosed_children.len(),
        "every call_entry must have a matching call_exit"
    );
}

/// Assert that every `step` event carries a strictly non-decreasing
/// `step_index`.
fn assert_step_indices_monotonic(doc: &serde_json::Value) {
    let mut last = -1i64;
    for ev in doc["events"].as_array().expect("events array") {
        if ev["kind"] != "step" {
            continue;
        }
        let idx = ev["step_index"]
            .as_i64()
            .expect("step_index must be present on step events");
        assert!(
            idx > last,
            "step_index must strictly increase; got {idx} after {last}"
        );
        last = idx;
    }
}

/// Assert `metadata.program` identifies the recorded `.move` source file
/// (canonical path ending in `<want>.move` so Ctrl+R re-recording can locate
/// the source file on disk).
fn assert_metadata_program_is(doc: &serde_json::Value, want: &str) {
    let prog = doc["metadata"]["program"]
        .as_str()
        .expect("metadata.program str");
    let expected_suffix = format!("{want}.move");
    assert!(
        prog == want
            || prog.ends_with(&format!("/{expected_suffix}"))
            || prog.ends_with(&format!("\\{expected_suffix}")),
        "metadata.program should be the canonical .move path ending in `{expected_suffix}`; got `{prog}`",
    );
}

/// Assert the path table lists exactly the `flow_test.move` source.
fn assert_paths_contains_flow_test(doc: &serde_json::Value) {
    let paths: Vec<&str> = doc["paths"]
        .as_array()
        .expect("paths array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        paths.iter().any(|p| p.ends_with("flow_test.move")),
        "expected flow_test.move in paths table; got {paths:?}",
    );
}

/// Collect all (varname, value) pairs from the merged `step` event in
/// emission order.  Asserts that every value's `kind` is one of the
/// expected set.  An unexpected kind is a hard error so the test
/// author is forced to extend the test rather than weaken it.
fn collect_step_vars(
    doc: &serde_json::Value,
    allowed_kinds: &[&str],
) -> Vec<(String, serde_json::Value)> {
    let mut out = Vec::new();
    for ev in doc["events"].as_array().expect("events array") {
        if ev["kind"] != "step" {
            continue;
        }
        let Some(vars) = ev["vars"].as_array() else {
            continue;
        };
        for v in vars {
            let name = v["varname"].as_str().expect("varname").to_string();
            let value = &v["value"];
            let kind = value["kind"].as_str().expect("value.kind");
            assert!(
                allowed_kinds.contains(&kind),
                "variable `{name}` has unexpected ValueRecord kind `{kind}` \
                 (allowed = {allowed_kinds:?}); if a new variant has landed, \
                 extend this test to assert on it explicitly rather than \
                 weakening the check.  Full value: {value}",
            );
            out.push((name, value.clone()));
        }
    }
    out
}

/// Returns the unique set of `(varname, decoded_int)` pairs surfacing
/// in the merged step event (deduplicated, order-preserving).  Useful
/// for asserting "this Int value, attached to this name, was observed
/// at least once during the function".
///
/// Note: as the converter learned to emit typed compound values
/// (`Sequence` / `Struct` / `Tuple` for Move vectors / structs / tuple
/// returns) we expanded the allowed-kinds list passed to
/// [`collect_step_vars`] so nested compound payloads do not trip the
/// "unexpected ValueRecord kind" hard error.  This helper still only
/// returns scalar `Int` leaves — compound walks belong to the test
/// using them.
fn unique_int_pairs(doc: &serde_json::Value) -> Vec<(String, i64)> {
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for (name, value) in collect_step_vars(
        doc,
        &[
            "BigInt",
            "Bool",
            "Int",
            "Raw",
            "Reference",
            "String",
            "Sequence",
            "Struct",
            "Tuple",
            "Variant",
        ],
    ) {
        if value["kind"] == "Int" {
            let i = value["i"].as_i64().expect("Int.i");
            if seen.insert((name.clone(), i)) {
                out.push((name, i));
            }
        }
    }
    out
}

/// Returns the unique set of (varname, printed_repr) pairs for `Raw`-,
/// `String`-, or `Bool`-kind values in the merged step event.
///
/// The Move recorder emits printed-form values in three shapes depending
/// on the underlying VM value:
///   * struct / address / vector text → `ValueRecord::String` (kind="String", text=...)
///   * boolean predicates             → `ValueRecord::Bool`   (kind="Bool",   text="true"|"false")
///   * pre-fix everything else        → `ValueRecord::Raw`    (kind="Raw",    r=...)
///
/// Prior to the `codetracer_trace_writer_nim::register_variable_with_full_value`
/// fix the FFI wrapper flattened all three into `ValueRecord::Raw`, so
/// pre-existing tests used `r` for everything. The recorder's *intent*
/// (a printed scalar / boolean text) is unchanged, so this helper
/// coalesces the variants — picking `text` from String/Bool and `r`
/// from Raw. Per-test assertions now exercise the typed shape directly
/// where possible (e.g. asserting `kind=="Bool"` and `b==true`).
fn unique_raw_pairs(doc: &serde_json::Value) -> Vec<(String, String)> {
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for (name, value) in collect_step_vars(
        doc,
        &[
            "BigInt",
            "Bool",
            "Int",
            "Raw",
            "Reference",
            "String",
            "Sequence",
            "Struct",
            "Tuple",
            "Variant",
        ],
    ) {
        let payload = match value["kind"].as_str() {
            Some("Raw") => value["r"].as_str().map(|s| s.to_string()),
            Some("String") => value["text"].as_str().map(|s| s.to_string()),
            Some("Bool") => value["text"].as_str().map(|s| s.to_string()),
            _ => None,
        };
        if let Some(r) = payload {
            if seen.insert((name.clone(), r.clone())) {
                out.push((name, r));
            }
        }
    }
    out
}

/// Returns the unique set of (varname, bool_value) pairs for `Bool`-kind
/// values in the merged step event. Allows asserting on the strongest
/// typed shape — kind="Bool", b=true/false, text="true"/"false" — rather
/// than the historical Raw-coerced stringification.
/// Collect every `kind:"Sequence"` value's element-int list (only
/// pulling sequences whose elements are all `Int` leaves) from the
/// merged step's vars.  Used by `test_vectors_*` to assert that each
/// successive `vector::push_back(_, N)` shape surfaces as a typed
/// Sequence carrying the expected children, rather than as a printed
/// `Raw` / `String` payload.
fn collect_sequence_int_lists(doc: &serde_json::Value) -> Vec<Vec<i64>> {
    let mut out = Vec::new();
    for (_, value) in collect_step_vars(
        doc,
        &[
            "BigInt",
            "Bool",
            "Int",
            "Raw",
            "Reference",
            "String",
            "Sequence",
            "Struct",
            "Tuple",
            "Variant",
        ],
    ) {
        if value["kind"] != "Sequence" {
            continue;
        }
        let Some(elems) = value["elements"].as_array() else {
            continue;
        };
        let mut ints = Vec::with_capacity(elems.len());
        let mut all_ints = true;
        for e in elems {
            if e["kind"] == "Int" {
                ints.push(e["i"].as_i64().expect("Int.i"));
            } else {
                all_ints = false;
                break;
            }
        }
        if all_ints {
            out.push(ints);
        }
    }
    out
}

/// Collect every `kind:"Struct"` value's field-Int list (only pulling
/// structs whose fields are all `Int` leaves) from the merged step's
/// vars.  Used by `test_structs_*` to assert that each successive
/// `Point { x, y }` / `Wallet { balance, id }` shape surfaces as a
/// typed Struct carrying the expected children, rather than as a
/// printed `Raw` / `String` payload.  Nested structs (Rectangle whose
/// first field is a Point) are skipped — the test asserts on the
/// inner Point and Wallet shapes directly.
fn collect_struct_int_lists(doc: &serde_json::Value) -> Vec<Vec<i64>> {
    let mut out = Vec::new();
    for (_, value) in collect_step_vars(
        doc,
        &[
            "BigInt",
            "Bool",
            "Int",
            "Raw",
            "Reference",
            "String",
            "Sequence",
            "Struct",
            "Tuple",
            "Variant",
        ],
    ) {
        if value["kind"] != "Struct" {
            continue;
        }
        let Some(fields) = value["field_values"].as_array() else {
            continue;
        };
        let mut ints = Vec::with_capacity(fields.len());
        let mut all_ints = true;
        for f in fields {
            if f["kind"] == "Int" {
                ints.push(f["i"].as_i64().expect("Int.i"));
            } else {
                all_ints = false;
                break;
            }
        }
        if all_ints {
            out.push(ints);
        }
    }
    out
}

fn unique_bool_pairs(doc: &serde_json::Value) -> Vec<(String, bool)> {
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for (name, value) in collect_step_vars(
        doc,
        &[
            "BigInt",
            "Bool",
            "Int",
            "Raw",
            "Reference",
            "String",
            "Sequence",
            "Struct",
            "Tuple",
            "Variant",
        ],
    ) {
        if value["kind"] == "Bool" {
            let b = value["b"].as_bool().expect("Bool.b");
            // Spec invariant from streaming_value_encoder.writeBool: the
            // text field is always the lower-case stringification.
            let text = value["text"].as_str().expect("Bool.text");
            assert_eq!(
                text,
                if b { "true" } else { "false" },
                "Bool ValueRecord.text must mirror b; got value={value}"
            );
            if seen.insert((name.clone(), b)) {
                out.push((name, b));
            }
        }
    }
    out
}

// ===========================================================================
// test_loops — control flow: while + loop/break + if/else
// ===========================================================================

/// Records `flow_test::test_loops` and asserts the recorder pinned the
/// canonical loop terminal values (`counter==10`, `accumulator==55`,
/// `power==128`, `iterations==7`, `grade==1`).
///
/// Note: the recorded fixture has no source map, so all of the
/// function body collapses into a single merged `step` event with the
/// full `vars` snapshot — the spec-correct per-source-line stepping
/// invariant (one `step` per loop iteration) is exercised by the
/// synthetic-source-map sibling `test_loops_one_step_per_source_line`
/// (which now passes against the recorder's backward-jump detection).
#[test]
fn test_loops_via_ct_print_full() {
    let (doc, _) = record_and_dump_full("test_loops_via_ct_print_full", "test_loops");

    assert_metadata_program_is(&doc, "flow_test");
    assert_paths_contains_flow_test(&doc);

    // ----- Function table --------------------------------------------------
    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    // `<toplevel>` heads the table: it is the call tree's root, which
    // `start` registers before any function the recorder declares
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(functions, vec!["<toplevel>", "test_loops"]);

    // ----- counts (recorder-internal: one merged step / call) -------------
    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(1), "steps; counts={counts}");
    // The `<toplevel>` frame counts as a call: `start` opens it at depth 0
    // as the call tree's root, before any call the recorder makes
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(counts["calls"].as_u64(), Some(2), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}",
    );

    // ----- events: 2 call_entry + 1 step + 2 call_exit = 5 ----------------
    let events = doc["events"].as_array().expect("events array");
    // One of the call frames is `<toplevel>`, the call tree's root that
    // `start` opens at depth 0 and the recorder closes on exit
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(events.len(), 5, "events.len()");
    assert_step_indices_monotonic(&doc);

    // `<toplevel>` opens first: it is the call tree's root, which `start`
    // opens at depth 0 before any call the recorder makes
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(
        observed_call_sequence(&doc),
        vec!["<toplevel>".to_string(), "test_loops".to_string()]
    );
    let exits = observed_exit_sequence(&doc);
    // One frame more than the recorder's own: `<toplevel>` roots the call
    // tree at depth 0, opened by `start`
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(exits.len(), 2);
    assert_eq!(exits[0].0, "test_loops");
    assert_eq!(exits[0].1["kind"].as_str(), Some("Void"));

    // ----- The canonical loop terminal values must surface ----------------
    // While loop reaches counter=10, accumulator=55.  loop/break finds
    // power=128 after iterations=7.  if/else picks grade=1.
    //
    // All of these surface as `Int` ValueRecords on the merged step's
    // `vars` array (under the synthetic `stack_top` / `popped` /
    // `local_*` names the Move recorder uses for stack slots and
    // function-frame locals).
    let ints = unique_int_pairs(&doc);
    let int_set: std::collections::BTreeSet<(String, i64)> = ints.iter().cloned().collect();

    // The Move converter resolves each function-frame local slot to a
    // source-level name by reading the package's compiler-emitted
    // debug-info JSON sidecar at
    //   <package_root>/build/<PackageName>/debug_info/<Module>.json
    // (see `crate::move_debug_info`).  The sidecar's
    // `function_map[binary_member_index].locals` array is in
    // slot-allocation order and the loader strips the compiler-internal
    // `#scope#unique` suffix (e.g. `accumulator#1#0` -> `accumulator`)
    // so the resulting names match the source.  Compiler-generated
    // temps that lack a source-level counterpart (the `let grade = if
    // (...) { 1 } else { 0 }` rhs gets folded into a `%#1` temp because
    // `grade` itself is dead beyond the immediately-following
    // `assert!`) keep their `%#N` form so they're visually distinct
    // from real user bindings.
    //
    // Slot-by-slot mapping for test_loops (pinned by the Sui compiler
    // emitted at `build/flow_test/debug_info/flow_test.json`,
    // `function_map["13"].locals`):
    //   slot 0 -> %#1            (the if-result feeding `grade`; folded)
    //   slot 1 -> accumulator    (reaches 55)
    //   slot 2 -> counter        (reaches 10)
    //   slot 3 -> iterations     (reaches 7)
    //   slot 4 -> power          (reaches 128)
    let must_observe: &[(&str, i64)] = &[
        // grade = 1, surfaced via the compiler-generated `%#1` temp
        ("%#1", 1),
        // accumulator = 55
        ("accumulator", 55),
        // counter = 10
        ("counter", 10),
        // iterations = 7
        ("iterations", 7),
        // power = 128
        ("power", 128),
    ];
    for (n, v) in must_observe {
        assert!(
            int_set.contains(&((*n).to_string(), *v)),
            "expected `{n}` = {v} in test_loops merged step; observed = {ints:?}"
        );
    }

    // ----- Boolean conditional branch outcomes -----------------------------
    // Every `if` / `while` predicate evaluation pushes a Move bool which
    // the recorder now serialises as a typed `ValueRecord::Bool`
    // (kind="Bool", b=true|false, text="true"|"false") — previously the
    // FFI wrapper flattened these into Raw `"true"`/`"false"` strings.
    // We keep a Raw/String/Bool-coalescing helper (`unique_raw_pairs`)
    // for backward-compatible printed-form assertions and ALSO assert
    // on the typed Bool shape directly so any future regression toward
    // Raw is loud.
    let raws = unique_raw_pairs(&doc);
    assert!(
        raws.iter().any(|(_, r)| r == "true"),
        "expected at least one `true` printed-form value (loop predicates); got {raws:?}",
    );
    assert!(
        raws.iter().any(|(_, r)| r == "false"),
        "expected at least one `false` printed-form value (loop terminator); got {raws:?}",
    );
    let bools = unique_bool_pairs(&doc);
    assert!(
        bools.iter().any(|(_, b)| *b),
        "expected at least one typed `Bool {{b:true,text:\"true\"}}` value (loop predicates); got {bools:?}",
    );
    assert!(
        bools.iter().any(|(_, b)| !*b),
        "expected at least one typed `Bool {{b:false,text:\"false\"}}` value (loop terminator); got {bools:?}",
    );
}

/// Spec-correct expectation: each iteration of a loop body emits one
/// step event at the corresponding source line.  The CodeTracer recorder
/// test requirements state:
///
/// > A `for i in 0..10` loop must produce exactly 10 step events at
/// > the loop body.
///
/// This test feeds the converter a synthetic NDJSON trace that models
/// a 10-iteration loop body in bytecode (each iteration is one
/// "loop-body" Instruction at pc=2 followed by a backward branch to
/// pc=2 for the next iteration).  The accompanying source map maps
/// every body pc to source-line 6, so a recorder that merely deduped
/// "consecutive same-line" instructions would collapse all ten
/// iterations into a single step.  The spec-compliant recorder
/// detects the backward `pc` deltas (`prev_pc > current_pc`) and
/// force-emits a step at each iteration boundary even when the line
/// is unchanged — yielding exactly 10 body-line steps.
///
/// The integration `test_loops_via_ct_print_full` test cannot exercise
/// this directly because the .mvsm-driven `SourceMapResolver` is a
/// follow-up and the recorded fixture has no live source map; this
/// synthetic test is the canonical pin for the per-source-line
/// invariant until then.
#[test]
fn test_loops_one_step_per_source_line() {
    use codetracer_trace_types::TraceLowLevelEvent;
    use codetracer_trace_writer_nim::non_streaming_trace_writer::NonStreamingTraceWriter;

    // Source map: pc=0 (preamble) -> line 5, pc=1 (loop guard) -> line 5,
    //             pc=2 (body)     -> line 6, pc=3 (postamble) -> line 7.
    let source_map = SourceMapResolver::from_entries(vec![
        ("loops".to_string(), 0, "loops.move".to_string(), 5),
        ("loops".to_string(), 1, "loops.move".to_string(), 5),
        ("loops".to_string(), 2, "loops.move".to_string(), 6),
        ("loops".to_string(), 3, "loops.move".to_string(), 7),
    ]);

    // Build a 10-iter loop:
    //   pc=0 (preamble), pc=1 (guard), { pc=2 (body), pc=1 (guard) }*10, pc=3 (postamble)
    // The pc=1 guard re-entries are backward jumps relative to the
    // immediately-preceding pc=2 body instruction, and likewise pc=2
    // body re-entries are forward but follow a pc=1 guard which sits
    // on the same source line as pc=0 — so without backward-jump
    // detection the body line would dedup to a single step.
    let mut lines: Vec<String> = vec![
        r#"{"version":3}"#.to_string(),
        r#"{"OpenFrame":{"frame":{"frame_id":1,"function_name":"ten_iter_loop","module":{"address":"0x0","name":"loops"},"type_instantiation":[],"parameters":[],"return_types":[],"locals_types":[],"is_native":false},"gas_left":1000000}}"#.to_string(),
        r#"{"Instruction":{"type_parameters":[],"pc":0,"gas_left":999999,"instruction":"Nop"}}"#.to_string(),
    ];
    for i in 0..10 {
        let g = 999_998 - 2 * i;
        let b = g - 1;
        lines.push(format!(
            r#"{{"Instruction":{{"type_parameters":[],"pc":1,"gas_left":{g},"instruction":"Lt"}}}}"#
        ));
        lines.push(format!(
            r#"{{"Instruction":{{"type_parameters":[],"pc":2,"gas_left":{b},"instruction":"Nop"}}}}"#
        ));
    }
    lines.push(
        r#"{"Instruction":{"type_parameters":[],"pc":3,"gas_left":999000,"instruction":"Ret"}}"#
            .to_string(),
    );
    lines.push(r#"{"CloseFrame":{"frame_id":1,"return_":[],"gas_left":998999}}"#.to_string());
    let ndjson = lines.join("\n");

    let source_path = std::path::Path::new("loops.move");
    let mut writer = NonStreamingTraceWriter::new("loops.move", &[]);
    converter::convert_trace_into_writer(ndjson.as_bytes(), &source_map, source_path, &mut writer)
        .expect("convert_trace_into_writer should succeed");

    let body_steps = writer
        .events
        .iter()
        .filter(|e| matches!(e, TraceLowLevelEvent::Step(s) if s.line.0 == 6))
        .count();
    assert_eq!(
        body_steps, 10,
        "expected exactly 10 step events on the loop body line (line 6); \
         backward-jump detection must force-emit a step at every loop \
         iteration boundary even when the resolved source line matches \
         the previous step.  observed body_steps={body_steps}; events={:?}",
        writer.events
    );
}

// ===========================================================================
// test_nested_calls — function calls ≥3 deep + tuple return
// ===========================================================================

/// Records `flow_test::test_nested_calls`.  The Move source calls
/// `compute_triple(12, 8)` which internally calls `max_u64(12, 8)`,
/// then `min_u64` twice and `max_u64` once more on the result.  Five
/// helper-function invocations plus the test entry = 6 frames.
///
/// `call_entry` events now appear in spec-correct entry order
/// (outermost / first-opened first) — the CTFS multi-stream writer
/// allocates `call_key` at OpenFrame and serialises records in
/// `call_key` order via `flushCompletedCalls`, mirroring every other
/// recorder in the workspace.  Tests below pin that entry order
/// exactly so any future regression toward close-frame LIFO is caught.
#[test]
fn test_nested_calls_via_ct_print_full() {
    let (doc, _) = record_and_dump_full("test_nested_calls_via_ct_print_full", "test_nested_calls");

    assert_metadata_program_is(&doc, "flow_test");
    assert_paths_contains_flow_test(&doc);

    // ----- Function table — order is writer-assignment order --------------
    // The recorder registers function names at OpenFrame time, so the
    // table order is entry order: outermost test entry first, then each
    // distinct callee in first-call order (compute_triple, max_u64
    // inside compute_triple, then min_u64 from the outer max_u64
    // expression).
    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    // `<toplevel>` heads the table: it is the call tree's root, which
    // `start` registers before any function the recorder declares
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(
        functions,
        vec![
            "<toplevel>",
            "test_nested_calls",
            "compute_triple",
            "max_u64",
            "min_u64"
        ],
        "function table order should be writer-assignment order; \
         change here means the converter changed function-registration timing"
    );

    // ----- counts -----------------------------------------------------------
    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(1), "steps; counts={counts}");
    // The `<toplevel>` frame counts as a call: `start` opens it at depth 0
    // as the call tree's root, before any call the recorder makes
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(counts["calls"].as_u64(), Some(7), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}",
    );

    // 1 step + 6 call_entry + 6 call_exit = 13 events.
    let events = doc["events"].as_array().expect("events array");
    // One of the call frames is `<toplevel>`, the call tree's root that
    // `start` opens at depth 0 and the recorder closes on exit
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(events.len(), 15, "events.len()");
    assert_step_indices_monotonic(&doc);

    // ----- Call-entry sequence (entry order) ------------------------------
    // `<toplevel>` opens first: it is the call tree's root, which `start`
    // opens at depth 0 before any call the recorder makes
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            "<toplevel>".to_string(),
            // test_nested_calls itself (the outer test entry)
            "test_nested_calls".to_string(),
            // compute_triple(12, 8)
            "compute_triple".to_string(),
            // max_u64(12, 8) inside compute_triple
            "max_u64".to_string(),
            // min_u64(x, y) = min_u64(12, 8)
            "min_u64".to_string(),
            // min_u64(15, 20)
            "min_u64".to_string(),
            // outer max_u64 over the two mins
            "max_u64".to_string(),
        ],
        "call_entry sequence pins the spec-correct entry order"
    );

    // ----- Return values (Int + Tuple + Void) -----------------------------
    // `compute_triple` returns the tuple `(20, 96, 12)` — three u64
    // values.  The recorder now surfaces the *full* tuple as a typed
    // `ValueRecord::Tuple` carrying three `Int` elements, rather than
    // silently truncating to the first element.  See
    // `test_nested_calls_tuple_return_decodes_full_tuple` for the
    // dedicated typed-shape pin.  Exits are emitted in LIFO close order
    // (innermost frame closes first; the outer `test_nested_calls` entry
    // is the last frame still open and closes last — toplevel Return,
    // N+1 model): the inner max_u64(12,8) closes first, then
    // compute_triple, then the two sibling min_u64 calls, then the outer
    // max_u64, then the test entry.
    let exits = observed_exit_sequence(&doc);
    let exit_pairs: Vec<(String, Option<i64>)> = exits
        .iter()
        .map(|(f, rv)| {
            let kind = rv["kind"].as_str().unwrap_or("");
            let i = if kind == "Int" {
                Some(rv["i"].as_i64().expect("Int.i"))
            } else {
                None
            };
            (f.clone(), i)
        })
        .collect();
    // Exits run by `last_step_id` ascending, then `call_key` descending —
    // the spec's tie-break, and the whole of the order here because every
    // call in this recording reports `last_step_id` 0 (trace-events.md,
    // §"Assembling an event stream: storage order is not event order").
    // Descending `call_key` is the reverse of the entry order, and it also
    // satisfies the subtree rule the same section states: the inner
    // `max_u64` (call_key 3) is compute_triple's (call_key 2) only child,
    // and closes before it.
    assert_call_exit_order_conforms(&doc);
    assert_eq!(
        exit_pairs,
        vec![
            ("max_u64".to_string(), Some(15)),
            ("min_u64".to_string(), Some(15)),
            ("min_u64".to_string(), Some(8)),
            // The inner max_u64, called from inside compute_triple.
            ("max_u64".to_string(), Some(12)),
            // compute_triple's return is a Tuple (not an Int), so the
            // shorthand `Option<i64>` projector reports `None` here —
            // the full Tuple shape is asserted explicitly below.
            ("compute_triple".to_string(), None),
            ("test_nested_calls".to_string(), None), // Void
            ("<toplevel>".to_string(), None),        // Void, the call tree's root
        ]
    );

    // Strict tuple-shape assertion: kind=Tuple, three Int elements
    // [20, 96, 12].  Pinned exactly so any future regression toward
    // truncation / re-shaping shows up here.  compute_triple holds
    // call_key 2, so under the descending-call_key tie-break it lands at
    // exits[4].
    let compute_triple_rv = &exits[4].1;
    assert_eq!(compute_triple_rv["kind"].as_str(), Some("Tuple"));
    let tuple_elems = compute_triple_rv["elements"]
        .as_array()
        .expect("Tuple.elements");
    assert_eq!(tuple_elems.len(), 3);
    assert_eq!(tuple_elems[0]["kind"].as_str(), Some("Int"));
    assert_eq!(tuple_elems[0]["i"].as_i64(), Some(20));
    assert_eq!(tuple_elems[1]["kind"].as_str(), Some("Int"));
    assert_eq!(tuple_elems[1]["i"].as_i64(), Some(96));
    assert_eq!(tuple_elems[2]["kind"].as_str(), Some("Int"));
    assert_eq!(tuple_elems[2]["i"].as_i64(), Some(12));

    // ----- Argument decoding on call_entry --------------------------------
    // The recorder is supposed to decode each call's args.  Pin the
    // arg values for every helper invocation in entry order.  Indexing
    // mirrors `observed_call_sequence` above: 0=<toplevel>,
    // 1=test_nested_calls, 2=compute_triple, 3=inner max_u64,
    // 4=first min_u64, 5=second min_u64, 6=outer max_u64.
    let entries: Vec<&serde_json::Value> = doc["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "call_entry")
        .collect();
    let arg_ints = |idx: usize| -> Vec<i64> {
        entries[idx]["args"]
            .as_array()
            .expect("args array")
            .iter()
            .map(|a| a["value"]["i"].as_i64().expect("arg Int.i"))
            .collect()
    };
    assert!(
        entries[1]["args"].as_array().unwrap().is_empty(),
        "test_nested_calls itself takes no args"
    );
    assert_eq!(arg_ints(2), vec![12, 8], "compute_triple(12,8)");
    assert_eq!(
        arg_ints(3),
        vec![12, 8],
        "max_u64(12,8) inside compute_triple"
    );
    assert_eq!(arg_ints(4), vec![12, 8], "first min_u64(12,8)");
    assert_eq!(arg_ints(5), vec![15, 20], "second min_u64(15,20)");
    assert_eq!(
        arg_ints(6),
        vec![8, 15],
        "outer max_u64(min_u64(12,8), min_u64(15,20))"
    );

    // ----- The compute_triple decomposition surfaces in the logical step -
    // `compute_triple(12, 8)` yields `(sum=20, product=96, max=12)`.  All
    // three land as typed Int variable snapshots on the line-level logical
    // step that `ct print --full` surfaces (sum -> local_4=20,
    // product -> local_3=96, max -> local_2=12).  The later
    // `scaled = product * SCALE_FACTOR = 9600` write lands on a subsequent
    // column-nudge step (a distinct source statement) that the
    // logical-step view — aligned with logicalStepCount — does not carry.
    let ints = unique_int_pairs(&doc);
    let int_vals: std::collections::BTreeSet<i64> = ints.into_iter().map(|(_, v)| v).collect();
    for want in [20_i64, 96, 12] {
        assert!(
            int_vals.contains(&want),
            "expected compute_triple result value {want} in vars; got {int_vals:?}",
        );
    }
}

#[test]
fn test_nested_calls_tuple_return_decodes_full_tuple() {
    let (doc, _) = record_and_dump_full(
        "test_nested_calls_tuple_return_decodes_full_tuple",
        "test_nested_calls",
    );
    let exits = observed_exit_sequence(&doc);
    let compute_triple = exits
        .iter()
        .find(|(f, _)| f == "compute_triple")
        .expect("compute_triple should appear in exit sequence");
    // Spec-correct: the tuple decodes as a Tuple ValueRecord with three
    // Int elements [20, 96, 12].  Sequence is also accepted because a
    // future converter could reasonably model variadic returns as a
    // typed sequence — both shapes preserve all three elements.
    let kind = compute_triple.1["kind"].as_str().unwrap_or("");
    assert!(
        kind == "Tuple" || kind == "Sequence",
        "expected Tuple/Sequence ValueRecord for compute_triple's tuple \
         return; got kind={kind} (full = {})",
        compute_triple.1
    );
    let elems = compute_triple.1["elements"]
        .as_array()
        .expect("Tuple/Sequence.elements");
    let ints: Vec<i64> = elems
        .iter()
        .map(|e| e["i"].as_i64().expect("element Int.i"))
        .collect();
    assert_eq!(
        ints,
        vec![20, 96, 12],
        "compute_triple's full tuple return must surface as [20, 96, 12]"
    );
}

// ===========================================================================
// test_vectors — vector<u64> push/pop/borrow/length/sum
// ===========================================================================

/// Records `flow_test::test_vectors`.  The Move source pushes
/// `[10, 20, 30, 40, 50]`, computes `vector::length` (5),
/// `vector::borrow` at indices 0 and 4 (10, 50), calls
/// `vector_sum` (150), pops 50, and verifies new length is 4.
///
/// Vector values surface as typed `ValueRecord::Sequence` payloads
/// carrying recursively-converted children — the test pins each
/// expected element list shape so any future regression toward
/// printed-form `Raw`/`String` (the historical fallback) is caught.
/// See also `test_vectors_uses_sequence_value_record` for the dedicated
/// kind-presence pin.
#[test]
fn test_vectors_via_ct_print_full() {
    let (doc, _) = record_and_dump_full("test_vectors_via_ct_print_full", "test_vectors");

    assert_metadata_program_is(&doc, "flow_test");
    assert_paths_contains_flow_test(&doc);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    // `<toplevel>` heads the table: it is the call tree's root, which
    // `start` registers before any function the recorder declares
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(functions, vec!["<toplevel>", "test_vectors", "vector_sum"]);

    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(1));
    // The `<toplevel>` frame counts as a call: `start` opens it at depth 0
    // as the call tree's root, before any call the recorder makes
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(counts["calls"].as_u64(), Some(3));
    assert_eq!(counts["io_events"].as_u64(), Some(0));

    // 1 step + 3 call_entry + 3 call_exit = 7 events.
    let events = doc["events"].as_array().expect("events array");
    // One of the call frames is `<toplevel>`, the call tree's root that
    // `start` opens at depth 0 and the recorder closes on exit
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(events.len(), 7);
    assert_step_indices_monotonic(&doc);

    // `<toplevel>` opens first: it is the call tree's root, which `start`
    // opens at depth 0 before any call the recorder makes
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            "<toplevel>".to_string(),
            "test_vectors".to_string(),
            "vector_sum".to_string()
        ]
    );

    // ----- Return values --------------------------------------------------
    // LIFO close order: the inner vector_sum closes first; the outer
    // test_vectors entry is the last frame open (toplevel Return) and
    // closes last.
    let exits = observed_exit_sequence(&doc);
    // One frame more than the recorder's own: `<toplevel>` roots the call
    // tree at depth 0, opened by `start`
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(exits.len(), 3);
    assert_eq!(exits[0].0, "vector_sum");
    assert_eq!(exits[0].1["kind"].as_str(), Some("Int"));
    assert_eq!(exits[0].1["i"].as_i64(), Some(150), "vector_sum(v) == 150");
    assert_eq!(exits[1].0, "test_vectors");
    assert_eq!(exits[1].1["kind"].as_str(), Some("Void"));

    // ----- Vector contents must surface as typed Sequence values ----------
    // Walk the merged step's vars and collect each Sequence's element-int
    // list.  We expect every vector growth shape to appear as a typed
    // `kind:"Sequence"` payload with `Int`-leaf elements.
    let seq_int_lists = collect_sequence_int_lists(&doc);
    for want in [
        Vec::<i64>::new(),
        vec![10],
        vec![10, 20],
        vec![10, 20, 30],
        vec![10, 20, 30, 40],
        vec![10, 20, 30, 40, 50],
    ] {
        assert!(
            seq_int_lists.contains(&want),
            "expected vector contents `{want:?}` as a typed Sequence ValueRecord; \
             got Sequence shapes = {seq_int_lists:?}"
        );
    }

    // ----- Scalar Move semantics: len==5, len-after-pop==4, sum==150 ------
    let int_set: std::collections::BTreeSet<(String, i64)> =
        unique_int_pairs(&doc).into_iter().collect();
    let just_values: std::collections::BTreeSet<i64> = int_set.iter().map(|(_, v)| *v).collect();
    for want in [4, 5, 10, 50, 150] {
        assert!(
            just_values.contains(&want),
            "expected int value {want} (len/borrow/sum); got {just_values:?}"
        );
    }
}

#[test]
fn test_vectors_uses_sequence_value_record() {
    let (doc, _) = record_and_dump_full("test_vectors_uses_sequence_value_record", "test_vectors");
    let mut kinds = std::collections::BTreeSet::new();
    for ev in doc["events"].as_array().unwrap() {
        if ev["kind"] != "step" {
            continue;
        }
        for v in ev["vars"].as_array().cloned().unwrap_or_default() {
            if let Some(k) = v["value"]["kind"].as_str() {
                kinds.insert(k.to_string());
            }
        }
    }
    assert!(
        kinds.contains("Sequence"),
        "expected Sequence ValueRecord for vector contents; got {kinds:?}"
    );
    // Strict shape check: at least one Sequence whose elements are the
    // canonical [10, 20, 30, 40, 50] list pushed by `test_vectors`.
    let seq_lists = collect_sequence_int_lists(&doc);
    assert!(
        seq_lists.contains(&vec![10, 20, 30, 40, 50]),
        "expected the [10, 20, 30, 40, 50] vector contents as a typed \
         Sequence; got Sequence shapes = {seq_lists:?}"
    );
}

// ===========================================================================
// test_structs — struct creation + field access + destructuring
// ===========================================================================

/// Records `flow_test::test_structs`.  Constructs `Point { x: 3, y: 4 }`,
/// `Point { x: 7, y: 6 }`, sums them via `add_points` (returning
/// `Point { x: 10, y: 10 }`), builds a `Rectangle`, computes its area
/// (40), destructures the sum into `(px, py)`, builds a `Wallet`.
///
/// Struct values surface as typed `ValueRecord::Struct` payloads
/// carrying recursively-converted field children — the test pins the
/// observed Point shapes so any future regression toward the
/// historical `Raw`/`String` printed-form fallback is caught.  See
/// also `test_structs_uses_struct_value_record` for the dedicated
/// kind-presence pin.
#[test]
fn test_structs_via_ct_print_full() {
    let (doc, _) = record_and_dump_full("test_structs_via_ct_print_full", "test_structs");

    assert_metadata_program_is(&doc, "flow_test");
    assert_paths_contains_flow_test(&doc);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    // `<toplevel>` heads the table: it is the call tree's root, which
    // `start` registers before any function the recorder declares
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(
        functions,
        vec!["<toplevel>", "test_structs", "add_points", "rectangle_area"]
    );

    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(1));
    // The `<toplevel>` frame counts as a call: `start` opens it at depth 0
    // as the call tree's root, before any call the recorder makes
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(counts["calls"].as_u64(), Some(4));
    assert_eq!(counts["io_events"].as_u64(), Some(0));

    // 1 step + 3 call_entry + 3 call_exit = 7 events.
    let events = doc["events"].as_array().expect("events array");
    // One of the call frames is `<toplevel>`, the call tree's root that
    // `start` opens at depth 0 and the recorder closes on exit
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(events.len(), 9);
    assert_step_indices_monotonic(&doc);

    // `<toplevel>` opens first: it is the call tree's root, which `start`
    // opens at depth 0 before any call the recorder makes
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            "<toplevel>".to_string(),
            "test_structs".to_string(),
            "add_points".to_string(),
            "rectangle_area".to_string(),
        ]
    );

    // ----- Return values: add_points -> Struct(Point), area=40 -----------
    // Exits run by `last_step_id` ascending, then `call_key` descending —
    // the spec's tie-break, and the whole of the order here because every
    // call in this recording reports `last_step_id` 0 (trace-events.md,
    // §"Assembling an event stream: storage order is not event order").
    // Descending `call_key` is the reverse of the entry order: the last
    // helper called exits first, and `<toplevel>` (call_key 0) exits last.
    assert_call_exit_order_conforms(&doc);
    let exits = observed_exit_sequence(&doc);
    assert_eq!(exits[1].0, "add_points");
    // The Point struct return now surfaces as a typed
    // `ValueRecord::Struct` carrying two `Int` fields [x=10, y=10].
    assert_eq!(exits[1].1["kind"].as_str(), Some("Struct"));
    let p_fields = exits[1].1["field_values"]
        .as_array()
        .expect("Struct.field_values");
    assert_eq!(p_fields.len(), 2, "Point has two fields (x, y)");
    assert_eq!(p_fields[0]["kind"].as_str(), Some("Int"));
    assert_eq!(p_fields[0]["i"].as_i64(), Some(10), "Point.x == 10");
    assert_eq!(p_fields[1]["kind"].as_str(), Some("Int"));
    assert_eq!(p_fields[1]["i"].as_i64(), Some(10), "Point.y == 10");
    assert_eq!(exits[0].0, "rectangle_area");
    assert_eq!(exits[0].1["kind"].as_str(), Some("Int"));
    assert_eq!(exits[0].1["i"].as_i64(), Some(40));
    assert_eq!(exits[2].0, "test_structs");
    assert_eq!(exits[2].1["kind"].as_str(), Some("Void"));

    // ----- Every observed Point shape surfaces as Struct ------------------
    // Walk the logical step's vars and collect each Struct's flattened
    // Int-field list.  The (x, y) Point shapes built on the line-level
    // logical step that `ct print --full` surfaces are `[3,4]`, `[7,6]`,
    // and `[10,10]` (the add_points inputs and their sum).  The
    // `Wallet { balance: 1000, id: 1 }` binding is constructed on a
    // subsequent column-nudge step (a distinct source statement) that
    // the logical-step view — aligned with logicalStepCount — does not
    // carry.
    let struct_int_lists = collect_struct_int_lists(&doc);
    for want in [vec![3_i64, 4], vec![7, 6], vec![10, 10]] {
        assert!(
            struct_int_lists.contains(&want),
            "expected Struct field-Int shape `{want:?}` in vars; got Struct shapes = {struct_int_lists:?}"
        );
    }

    // ----- Scalar field values surfacing on the logical step ------------
    // The add_points inputs and their summed Point coordinates surface as
    // typed Int variable snapshots on the line-level logical step that
    // `ct print --full` presents: the two Point operands (3, 4) and
    // (7, 6) and the summed x-coordinate (10).  The later derived scalars
    // (sum_coords=20, area=40, Wallet.balance=1000) are computed on
    // subsequent column-nudge steps (distinct source statements) that the
    // logical-step view — aligned with logicalStepCount — does not carry;
    // the rectangle_area==40 result is already pinned exactly on the
    // rectangle_area call_exit above.
    let ints: std::collections::BTreeSet<i64> =
        unique_int_pairs(&doc).into_iter().map(|(_, v)| v).collect();
    for want in [3, 4, 6, 7, 10] {
        assert!(
            ints.contains(&want),
            "expected scalar value {want} (Point field / summed coord) in vars; got {ints:?}"
        );
    }
}

#[test]
fn test_structs_uses_struct_value_record() {
    let (doc, _) = record_and_dump_full("test_structs_uses_struct_value_record", "test_structs");
    let mut kinds = std::collections::BTreeSet::new();
    for ev in doc["events"].as_array().unwrap() {
        if ev["kind"] != "step" {
            continue;
        }
        for v in ev["vars"].as_array().cloned().unwrap_or_default() {
            if let Some(k) = v["value"]["kind"].as_str() {
                kinds.insert(k.to_string());
            }
        }
    }
    assert!(
        kinds.contains("Struct"),
        "expected Struct ValueRecord for Point/Rectangle/Wallet construction; got {kinds:?}"
    );
    // Strict shape check: at least one Struct whose fields are the
    // canonical Point { x: 3, y: 4 } shape.
    let struct_lists = collect_struct_int_lists(&doc);
    assert!(
        struct_lists.contains(&vec![3, 4]),
        "expected Point {{ x: 3, y: 4 }} as a typed Struct with Int field \
         values; got Struct shapes = {struct_lists:?}"
    );
}

// ===========================================================================
// test_references — & and &mut value reads + mutation through &mut
// ===========================================================================

/// Records `flow_test::test_references`.  Builds
/// `Point { x: 2, y: 3 }`, calls `scale_point(&mut p, 5)` to mutate
/// it to `Point { x: 10, y: 15 }`, reads `(read_x, read_y)` through an
/// `&p` ref, then calls `scale_point(&mut p, 3)` to reach `Point { x: 30, y: 45 }`.
#[test]
fn test_references_via_ct_print_full() {
    let (doc, _) = record_and_dump_full("test_references_via_ct_print_full", "test_references");

    assert_metadata_program_is(&doc, "flow_test");
    assert_paths_contains_flow_test(&doc);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    // `<toplevel>` heads the table: it is the call tree's root, which
    // `start` registers before any function the recorder declares
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(
        functions,
        vec!["<toplevel>", "test_references", "scale_point"]
    );

    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(1));
    // The `<toplevel>` frame counts as a call: `start` opens it at depth 0
    // as the call tree's root, before any call the recorder makes
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(counts["calls"].as_u64(), Some(4));
    assert_eq!(counts["io_events"].as_u64(), Some(0));

    // 1 step + 3 call_entry + 3 call_exit = 7 events.
    let events = doc["events"].as_array().expect("events array");
    // One of the call frames is `<toplevel>`, the call tree's root that
    // `start` opens at depth 0 and the recorder closes on exit
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(events.len(), 9);
    assert_step_indices_monotonic(&doc);

    // `<toplevel>` opens first: it is the call tree's root, which `start`
    // opens at depth 0 before any call the recorder makes
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            "<toplevel>".to_string(),
            "test_references".to_string(),
            "scale_point".to_string(),
            "scale_point".to_string(),
        ]
    );

    let exits = observed_exit_sequence(&doc);
    // Exits in LIFO close order: both scale_point calls (each returning
    // Void since they mutate-through-ref) close first in call order; the
    // outer test_references entry is the last frame open (toplevel
    // Return) and closes last.
    assert_eq!(exits[0].0, "scale_point");
    assert_eq!(exits[0].1["kind"].as_str(), Some("Void"));
    assert_eq!(exits[1].0, "scale_point");
    assert_eq!(exits[1].1["kind"].as_str(), Some("Void"));
    assert_eq!(exits[2].0, "test_references");
    assert_eq!(exits[2].1["kind"].as_str(), Some("Void"));

    // ----- &mut Point arg: surfaces as a typed Reference wrapping a Struct
    // The Move recorder now preserves the borrow wrapper around `&mut T`
    // / `&T` parameters, surfacing them as `ValueRecord::Reference` with
    // a `mutable` flag and a `dereferenced` Struct payload carrying the
    // pointee shape.  Both calls to `scale_point(&mut p, _)` borrow the
    // same `p` (frame-local index 0 in `test_references`'s frame), so
    // `address` is stable across the two calls and `mutable == true`.
    // See `test_references_use_typed_reference_value_record` for the
    // dedicated kind-presence pin.
    let entries: Vec<&serde_json::Value> = doc["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "call_entry")
        .collect();
    let scale_args = |idx: usize| -> (String, bool, Option<Vec<i64>>, Option<i64>) {
        let args = entries[idx]["args"].as_array().expect("args array");
        assert_eq!(args.len(), 2, "scale_point takes (&mut Point, u64)");
        let arg0 = &args[0]["value"];
        let arg1 = &args[1]["value"];
        let kind0 = arg0["kind"].as_str().expect("kind").to_string();
        let mutable0 = arg0["mutable"].as_bool().unwrap_or(false);
        let deref0 = &arg0["dereferenced"];
        let xy0 = deref0["field_values"].as_array().map(|fields| {
            fields
                .iter()
                .map(|f| f["i"].as_i64().expect("Int.i"))
                .collect::<Vec<_>>()
        });
        let i1 = arg1["i"].as_i64();
        (kind0, mutable0, xy0, i1)
    };
    // entries[0] is `<toplevel>`, the call tree's root that `start` opens
    // at depth 0 (trace-events.md, "Recorder Integration — Starting a
    // Recording"); entries[1] is the outer `test_references` entry (no
    // args); the two `scale_point(&mut mut_point, _)` calls land at
    // entries[2] and entries[3] in entry order.
    assert!(
        entries[1]["args"].as_array().unwrap().is_empty(),
        "test_references itself takes no args"
    );
    let (k0, m0, xy0, i0) = scale_args(2);
    assert_eq!(
        k0, "Reference",
        "scale_point's &mut Point arg surfaces as a typed Reference wrapper"
    );
    assert!(m0, "scale_point's first arg is `&mut Point`, not `&Point`");
    assert_eq!(
        xy0.as_deref(),
        Some(&[2_i64, 3][..]),
        "Point {{ x: 2, y: 3 }}"
    );
    assert_eq!(i0, Some(5), "scale_point's factor arg = 5");
    let (k1, m1, xy1, i1) = scale_args(3);
    assert_eq!(k1, "Reference");
    assert!(m1);
    assert_eq!(
        xy1.as_deref(),
        Some(&[10_i64, 15][..]),
        "Point {{ x: 10, y: 15 }} after first scale_point"
    );
    assert_eq!(i1, Some(3), "scale_point's second factor arg = 3");

    // Both `scale_point(&mut mut_point, _)` calls borrow the same Move
    // local, so the synthesised reference address must be stable across
    // call_entry events — verify so a future reshape that loses
    // borrow-identity (e.g. zeroing the address) is caught here.
    let address0 = entries[2]["args"][0]["value"]["address"].as_u64();
    let address1 = entries[3]["args"][0]["value"]["address"].as_u64();
    assert!(
        address0.is_some(),
        "Reference must carry a synthetic address"
    );
    assert_eq!(
        address0, address1,
        "both scale_point calls borrow the same `mut_point`; addresses should match"
    );

    // ----- Point shapes surface as typed Structs (incl. mutated copies) --
    // The Move source threads a single Point through two
    // `scale_point(&mut p, _)` calls: `[2,3]` scaled by 5 -> `[10,15]`
    // (via the intermediate `[10,3]` after the x-field write), then
    // scaled by 3 -> `[30,45]`.  Under column-aware step encoding the
    // recorder attaches each register/local write to the column-nudge
    // step current at that instruction; `ct print --full` surfaces the
    // line-level logical step whose variable snapshots span the first
    // scaled result.  The observed typed-Struct Point shapes in that
    // logical step are exactly `[2,3]`, `[10,3]`, and `[10,15]` — the
    // later `[30,15]`/`[30,45]` snapshots live on subsequent
    // column-nudge steps that the logical-step view (aligned with
    // logicalStepCount) does not carry.
    let struct_lists = collect_struct_int_lists(&doc);
    for want in [vec![2_i64, 3], vec![10, 3], vec![10, 15]] {
        assert!(
            struct_lists.contains(&want),
            "expected Point shape `{want:?}` as a typed Struct after mutation; \
             got Struct shapes = {struct_lists:?}"
        );
    }

    // ----- Scalar reads through `&p` surfacing in the logical step -------
    // The scalars carried by the logical step's variable snapshots are
    // the initial fields (2, 3), the scale factor (5), and the
    // first-scaled results (10, 15).
    let ints: std::collections::BTreeSet<i64> =
        unique_int_pairs(&doc).into_iter().map(|(_, v)| v).collect();
    for want in [2, 3, 5, 10, 15] {
        assert!(
            ints.contains(&want),
            "expected scalar value {want} (read through ref / first scale); got {ints:?}"
        );
    }
}

#[test]
fn test_references_use_typed_reference_value_record() {
    let (doc, _) = record_and_dump_full(
        "test_references_use_typed_reference_value_record",
        "test_references",
    );
    let mut kinds = std::collections::BTreeSet::new();
    for ev in doc["events"].as_array().unwrap() {
        if ev["kind"] != "call_entry" {
            continue;
        }
        for a in ev["args"].as_array().cloned().unwrap_or_default() {
            if let Some(k) = a["value"]["kind"].as_str() {
                kinds.insert(k.to_string());
            }
        }
    }
    assert!(
        kinds.contains("Reference") || kinds.contains("Pointer"),
        "expected Reference/Pointer ValueRecord for Move &mut/& args; got {kinds:?}"
    );
}

// ===========================================================================
// test_abort — error path: `abort E_TEST_ABORT` (code 42)
// ===========================================================================

/// Records `flow_test::test_abort`.  The Move source aborts with code
/// `E_TEST_ABORT = 42` after binding `x = 10` and `y = 0`.  This is
/// the `expected_failure` Move test pattern — the canonical Move
/// equivalent of "raise without handler (program-terminating)" from
/// the recorder spec's universal-checklist row.
#[test]
fn test_abort_via_ct_print_full() {
    let (doc, _) = record_and_dump_full("test_abort_via_ct_print_full", "test_abort");

    assert_metadata_program_is(&doc, "flow_test");
    assert_paths_contains_flow_test(&doc);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    // `<toplevel>` heads the table: it is the call tree's root, which
    // `start` registers before any function the recorder declares
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(functions, vec!["<toplevel>", "test_abort"]);

    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(1));
    // The `<toplevel>` frame counts as a call: `start` opens it at depth 0
    // as the call tree's root, before any call the recorder makes
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(counts["calls"].as_u64(), Some(2));
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(1),
        "abort must surface exactly one io_event of kind Error; counts={counts}",
    );

    // 1 step + 2 call_entry + 1 io + 2 call_exit = 6 events.
    let events = doc["events"].as_array().expect("events array");
    // One of the call frames is `<toplevel>`, the call tree's root that
    // `start` opens at depth 0 and the recorder closes on exit
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(events.len(), 6, "events.len()");
    assert_step_indices_monotonic(&doc);

    // `<toplevel>` opens first: it is the call tree's root, which `start`
    // opens at depth 0 before any call the recorder makes
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(
        observed_call_sequence(&doc),
        vec!["<toplevel>".to_string(), "test_abort".to_string()]
    );
    assert_call_exit_order_conforms(&doc);
    let exits = observed_exit_sequence(&doc);
    // One frame more than the recorder's own: `<toplevel>` roots the call
    // tree at depth 0, opened by `start`
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(exits.len(), 2);
    assert_eq!(exits[0].0, "test_abort");
    assert_eq!(exits[0].1["kind"].as_str(), Some("Void"));

    // ----- The `io` event: kind Error, text "ABORTED: code 42" ----------
    // The Move v3 trace format models `abort 42` as the sequence
    //   Instruction{ABORT} -> Effect::Pop(U64 42) -> Effect::ExecutionError("ABORTED")
    // and the `ExecutionError` payload itself is just the bare marker
    // `"ABORTED"`.  The recorder stitches the popped abort code back into
    // the io_event content so distinct abort sites surface distinct
    // payloads (see `test_abort_io_event_carries_abort_code`).
    let io = events
        .iter()
        .find(|e| e["kind"] == "io")
        .expect("expected one `io` event for the abort");
    assert_eq!(io["io_kind"].as_str(), Some("Error"));
    assert_eq!(io["text"].as_str(), Some("ABORTED: code 42"));
    assert_eq!(io["bytes_len"].as_u64(), Some(16));
    assert_eq!(io["io_index"].as_u64(), Some(0));
    assert_eq!(io["step_id"].as_u64(), Some(0));

    // ----- The abort code 42 must surface in the merged step's vars -------
    let int_set: std::collections::BTreeSet<i64> =
        unique_int_pairs(&doc).into_iter().map(|(_, v)| v).collect();
    assert!(
        int_set.contains(&42),
        "expected abort code 42 (E_TEST_ABORT) in vars; got {int_set:?}"
    );
    // y = 0 surfaces (it's the operand of the `y == 0` predicate that
    // triggers the abort).
    assert!(
        int_set.contains(&0),
        "expected y=0 in vars; got {int_set:?}"
    );
    // Limitation (upstream Sui Move compiler, not the recorder): the
    // source-level binding `let x: u64 = 10;` does NOT surface in the
    // trace because the Sui Move compiler's dead-code-elimination pass
    // drops `x` entirely — the abort branch never reads `x`, so no
    // `LD_U64 10` instruction is emitted into the bytecode and `x`
    // does not occupy any slot in `locals_types`.  Concrete evidence:
    // the compiler-emitted debug info at
    //   `test-programs/move/flow_test/build/flow_test/debug_info/flow_test.json`
    // shows `function_map["19"].locals == [["y#1#0", ...]]` — only
    // `y` survives, `x` is gone.
    //
    // The recorder cannot synthesise values that aren't in the trace
    // it consumes.  Three theoretically possible fixes, all outside
    // the recorder's current contract:
    //   (a) Re-record with a sui CLI built from source with the
    //       constant-folding / DCE passes disabled.  The Sui CLI is
    //       not Nix-packaged in this workspace, so this is blocked
    //       on workspace tooling.
    //   (b) Augment the recorder with a Move source-AST parser
    //       (e.g. via the upstream `move-compiler` crate) and a
    //       trivial-constant evaluator that synthesises `let x: u64
    //       = 10;` as a Write event the trace does not contain.
    //       Adding `move-compiler` would import the entire Move VM
    //       into this crate's dependency tree and is far out of scope.
    //   (c) Document as an inherent VM limitation — which is what
    //       this comment does.
    //
    // Pin the present-day shape here so any unexpected appearance of
    // `10` is caught (would indicate the Sui compiler stopped DCE'ing
    // dead let-bindings — extend the assertion above to require it).
    assert!(
        !int_set.contains(&10),
        "x=10 unexpectedly surfaced in test_abort vars — the upstream \
         Sui Move compiler appears to no longer DCE the dead \
         `let x: u64 = 10;` binding; extend the assertion above to \
         require it.  Got {int_set:?}"
    );
}

#[test]
fn test_abort_io_event_carries_abort_code() {
    let (doc, _) = record_and_dump_full("test_abort_io_event_carries_abort_code", "test_abort");
    let io = doc["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "io")
        .expect("io event");
    let text = io["text"].as_str().unwrap_or("");
    assert!(
        text.contains("42"),
        "expected abort code 42 to be embedded in the io event text; got `{text}`"
    );
}

// ===========================================================================
// test_fibonacci — repeated calls with varied arguments
// ===========================================================================

/// Records `flow_test::test_fibonacci`.  Calls `fibonacci(n)` for
/// `n in [0, 1, 5, 10, 15]`, expecting `[0, 1, 5, 55, 610]`.  Pins
/// every (arg, return) pair on the call_entry / call_exit events so a
/// regression in argument decoding or return decoding is caught.
#[test]
fn test_fibonacci_via_ct_print_full() {
    let (doc, _) = record_and_dump_full("test_fibonacci_via_ct_print_full", "test_fibonacci");

    assert_metadata_program_is(&doc, "flow_test");
    assert_paths_contains_flow_test(&doc);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    // `<toplevel>` heads the table: it is the call tree's root, which
    // `start` registers before any function the recorder declares
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(functions, vec!["<toplevel>", "test_fibonacci", "fibonacci"]);

    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(1));
    // The `<toplevel>` frame counts as a call: `start` opens it at depth 0
    // as the call tree's root, before any call the recorder makes
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(counts["calls"].as_u64(), Some(7));
    assert_eq!(counts["io_events"].as_u64(), Some(0));

    // 1 step + 6 call_entry + 6 call_exit = 13 events.
    let events = doc["events"].as_array().expect("events array");
    // One of the call frames is `<toplevel>`, the call tree's root that
    // `start` opens at depth 0 and the recorder closes on exit
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(events.len(), 15);
    assert_step_indices_monotonic(&doc);

    // ----- Call sequence: outer test entry + five fibonacci calls --------
    // `<toplevel>` opens first: it is the call tree's root, which `start`
    // opens at depth 0 before any call the recorder makes
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            "<toplevel>".to_string(),
            "test_fibonacci".to_string(),
            "fibonacci".to_string(),
            "fibonacci".to_string(),
            "fibonacci".to_string(),
            "fibonacci".to_string(),
            "fibonacci".to_string(),
        ]
    );

    // ----- Argument decoding: fibonacci(0,1,5,10,15) ----------------------
    // entries[0] is `<toplevel>`, the call tree's root that `start` opens
    // at depth 0 (trace-events.md, "Recorder Integration — Starting a
    // Recording"); entries[1] is the outer `test_fibonacci` (no args);
    // the five fibonacci(n) calls land at entries[2..7] in entry order.
    let entries: Vec<&serde_json::Value> = doc["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "call_entry")
        .collect();
    assert!(
        entries[1]["args"].as_array().unwrap().is_empty(),
        "test_fibonacci itself takes no args"
    );
    let fib_arg = |idx: usize| -> i64 {
        let args = entries[idx]["args"].as_array().expect("args array");
        assert_eq!(args.len(), 1, "fibonacci takes one u64 arg");
        args[0]["value"]["i"].as_i64().expect("arg Int.i")
    };
    assert_eq!(fib_arg(2), 0);
    assert_eq!(fib_arg(3), 1);
    assert_eq!(fib_arg(4), 5);
    assert_eq!(fib_arg(5), 10);
    assert_eq!(fib_arg(6), 15);

    // ----- Return values: F(n) for n in [0,1,5,10,15] = [0,1,5,55,610] ---
    // Exits run by `last_step_id` ascending, then `call_key` descending —
    // the spec's tie-break, and the whole of the order here because every
    // call in this recording reports `last_step_id` 0 (trace-events.md,
    // §"Assembling an event stream: storage order is not event order").
    // Descending `call_key` is the reverse of the entry order: the last
    // helper called exits first, and `<toplevel>` (call_key 0) exits last.
    // So the five fibonacci(n) returns read back-to-front: 610, 55, 5, 1, 0.
    assert_call_exit_order_conforms(&doc);
    let exits = observed_exit_sequence(&doc);
    assert_eq!(exits[4].0, "fibonacci");
    assert_eq!(exits[4].1["kind"].as_str(), Some("Int"));
    assert_eq!(exits[4].1["i"].as_i64(), Some(0));
    assert_eq!(exits[3].1["i"].as_i64(), Some(1));
    assert_eq!(exits[2].1["i"].as_i64(), Some(5));
    assert_eq!(exits[1].1["i"].as_i64(), Some(55));
    assert_eq!(exits[0].1["i"].as_i64(), Some(610));
    assert_eq!(exits[5].0, "test_fibonacci");
    assert_eq!(exits[5].1["kind"].as_str(), Some("Void"));
}

// ===========================================================================
// test_generics — generic Container<T> for T in {u64, bool, Point}
// ===========================================================================

/// Records `flow_test::test_generics`.  Wraps and unwraps three
/// different concrete types through the generic `Container<T>` and
/// `wrap_value<T>` / `unwrap_value<T>`.  Pins the printed form of the
/// `Container { value: ..., label: N }` per concrete `T`.
///
/// The `bool` arg of `wrap_value<bool>(true, 2)` now decodes through
/// the typed `ValueRecord::Bool` path (kind="Bool", b=true, text="true"),
/// the same shape every other Move bool flows through.  Pinned exactly
/// below; previously the streaming CBOR encoder for booleans omitted
/// the `text` field and the call-arg path surfaced `value.text == null`.
#[test]
fn test_generics_via_ct_print_full() {
    let (doc, _) = record_and_dump_full("test_generics_via_ct_print_full", "test_generics");

    assert_metadata_program_is(&doc, "flow_test");
    assert_paths_contains_flow_test(&doc);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    // `<toplevel>` heads the table: it is the call tree's root, which
    // `start` registers before any function the recorder declares
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(
        functions,
        vec!["<toplevel>", "test_generics", "wrap_value", "unwrap_value"]
    );

    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(1));
    // The `<toplevel>` frame counts as a call: `start` opens it at depth 0
    // as the call tree's root, before any call the recorder makes
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(counts["calls"].as_u64(), Some(8));
    assert_eq!(counts["io_events"].as_u64(), Some(0));

    // 1 step + 7 call_entry + 7 call_exit = 15 events.
    let events = doc["events"].as_array().expect("events array");
    // One of the call frames is `<toplevel>`, the call tree's root that
    // `start` opens at depth 0 and the recorder closes on exit
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(events.len(), 17);
    assert_step_indices_monotonic(&doc);

    // `<toplevel>` opens first: it is the call tree's root, which `start`
    // opens at depth 0 before any call the recorder makes
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            "<toplevel>".to_string(),
            "test_generics".to_string(),
            "wrap_value".to_string(),
            "unwrap_value".to_string(),
            "wrap_value".to_string(),
            "unwrap_value".to_string(),
            "wrap_value".to_string(),
            "unwrap_value".to_string(),
        ]
    );

    // ----- Per-type return values ----------------------------------------
    // The Move recorder now emits typed `ValueRecord::Struct` payloads
    // for Move struct returns (Container<T>) — `kind:"Struct"` with a
    // `field_values` array carrying the recursively-converted children.
    // Previously these surfaced as printed-form `String` values; the
    // typed shape lets the frontend object inspector walk fields
    // instead of re-parsing the rendered text.
    let exits = observed_exit_sequence(&doc);
    // Exits in LIFO close order.  The six wrap_value/unwrap_value calls
    // Exits run by `last_step_id` ascending, then `call_key` descending —
    // the spec's tie-break, and the whole of the order here because every
    // call in this recording reports `last_step_id` 0 (trace-events.md,
    // §"Assembling an event stream: storage order is not event order").
    // Descending `call_key` is the reverse of the entry order: the last
    // helper called exits first, and `<toplevel>` (call_key 0) exits last.
    assert_call_exit_order_conforms(&doc);
    // wrap_value<u64>(42, 1) -> Container { value: 42, label: 1 }
    //   field_values = [Int(42), Int(1)]
    assert_eq!(exits[5].0, "wrap_value");
    assert_eq!(exits[5].1["kind"].as_str(), Some("Struct"));
    let c1_fields = exits[5].1["field_values"]
        .as_array()
        .expect("Struct.field_values");
    assert_eq!(c1_fields.len(), 2, "Container has two fields");
    assert_eq!(c1_fields[0]["kind"].as_str(), Some("Int"));
    assert_eq!(c1_fields[0]["i"].as_i64(), Some(42));
    assert_eq!(c1_fields[1]["kind"].as_str(), Some("Int"));
    assert_eq!(c1_fields[1]["i"].as_i64(), Some(1));
    // unwrap_value<u64>(c1) -> 42
    assert_eq!(exits[4].0, "unwrap_value");
    assert_eq!(exits[4].1["kind"].as_str(), Some("Int"));
    assert_eq!(exits[4].1["i"].as_i64(), Some(42));
    // wrap_value<bool>(true, 2) -> Container { value: true, label: 2 }
    //   field_values = [Bool(true), Int(2)]
    assert_eq!(exits[3].0, "wrap_value");
    assert_eq!(exits[3].1["kind"].as_str(), Some("Struct"));
    let c2_fields = exits[3].1["field_values"]
        .as_array()
        .expect("Struct.field_values");
    assert_eq!(c2_fields.len(), 2);
    assert_eq!(c2_fields[0]["kind"].as_str(), Some("Bool"));
    assert_eq!(c2_fields[0]["b"].as_bool(), Some(true));
    assert_eq!(c2_fields[1]["kind"].as_str(), Some("Int"));
    assert_eq!(c2_fields[1]["i"].as_i64(), Some(2));
    // unwrap_value<bool>(c2) -> true.  The recorder builds
    // `ValueRecord::Bool` here, so this exit now surfaces with the
    // typed Bool variant (kind=Bool, b=true, text="true") rather than
    // the previous flattened Raw "true" string.
    assert_eq!(exits[2].0, "unwrap_value");
    assert_eq!(exits[2].1["kind"].as_str(), Some("Bool"));
    assert_eq!(exits[2].1["b"].as_bool(), Some(true));
    assert_eq!(exits[2].1["text"].as_str(), Some("true"));
    // wrap_value<Point>(pt, 3) -> Container { value: Point {...}, label: 3 }
    //   field_values = [Struct(Point{Int(5), Int(10)}), Int(3)]
    assert_eq!(exits[1].0, "wrap_value");
    assert_eq!(exits[1].1["kind"].as_str(), Some("Struct"));
    let c3_fields = exits[1].1["field_values"]
        .as_array()
        .expect("Struct.field_values");
    assert_eq!(c3_fields.len(), 2);
    assert_eq!(c3_fields[0]["kind"].as_str(), Some("Struct"));
    let pt_fields = c3_fields[0]["field_values"]
        .as_array()
        .expect("nested Point Struct.field_values");
    assert_eq!(pt_fields.len(), 2);
    assert_eq!(pt_fields[0]["kind"].as_str(), Some("Int"));
    assert_eq!(pt_fields[0]["i"].as_i64(), Some(5));
    assert_eq!(pt_fields[1]["kind"].as_str(), Some("Int"));
    assert_eq!(pt_fields[1]["i"].as_i64(), Some(10));
    assert_eq!(c3_fields[1]["kind"].as_str(), Some("Int"));
    assert_eq!(c3_fields[1]["i"].as_i64(), Some(3));
    // unwrap_value<Point>(c3) -> Point { x: 5, y: 10 } (typed Struct)
    assert_eq!(exits[0].0, "unwrap_value");
    assert_eq!(exits[0].1["kind"].as_str(), Some("Struct"));
    let pt5_fields = exits[0].1["field_values"]
        .as_array()
        .expect("Point Struct.field_values");
    assert_eq!(pt5_fields.len(), 2);
    assert_eq!(pt5_fields[0]["i"].as_i64(), Some(5));
    assert_eq!(pt5_fields[1]["i"].as_i64(), Some(10));
    // test_generics -> Void (toplevel Return, closes last)
    assert_eq!(exits[6].0, "test_generics");
    assert_eq!(exits[6].1["kind"].as_str(), Some("Void"));

    // ----- Generic argument decoding -------------------------------------
    // After the bool-text decoding fix, the `bool` argument to
    // wrap_value<bool>(true, 2) surfaces as a `Bool`-kind ValueRecord
    // with the printed boolean in `text` (the streaming CBOR encoder
    // for booleans now writes a 4-key map including `text: "true"|"false"`
    // alongside `kind`, `b`, and `type_id`, mirroring how Int/Float
    // populate `text` on the call-arg path).
    let entries: Vec<&serde_json::Value> = doc["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "call_entry")
        .collect();
    // entries[0] = <toplevel>; entries[1] = test_generics (no args);
    // entries[2..] = each helper
    // call in entry order.
    assert!(
        entries[1]["args"].as_array().unwrap().is_empty(),
        "test_generics itself takes no args"
    );
    // wrap_value<u64>(42, 1)
    let wv_u64_args = entries[2]["args"].as_array().unwrap();
    assert_eq!(wv_u64_args[0]["value"]["kind"].as_str(), Some("Int"));
    assert_eq!(wv_u64_args[0]["value"]["i"].as_i64(), Some(42));
    assert_eq!(wv_u64_args[1]["value"]["i"].as_i64(), Some(1));
    // wrap_value<bool>(true, 2)
    let wv_bool_args = entries[4]["args"].as_array().unwrap();
    assert_eq!(wv_bool_args[1]["value"]["i"].as_i64(), Some(2));
    // The bool arg surfaces as a Bool with `text="true"`.
    assert_eq!(wv_bool_args[0]["value"]["kind"].as_str(), Some("Bool"));
    assert_eq!(
        wv_bool_args[0]["value"]["text"].as_str(),
        Some("true"),
        "bool generic arg should carry text=`true`; got value={}",
        wv_bool_args[0]["value"],
    );
}

#[test]
fn test_generics_bool_arg_decodes_text() {
    let (doc, _) = record_and_dump_full("test_generics_bool_arg_decodes_text", "test_generics");
    // call_entry events appear in entry order: 0=<toplevel>,
    // 1=test_generics, 2=wrap_value<u64>, 3=unwrap_value<u64>,
    // 4=wrap_value<bool>.  Index 0 is the call tree's root that `start`
    // opens at depth 0 (trace-events.md, "Recorder Integration —
    // Starting a Recording"), so the recorder's own frames begin at 1.
    // The bool generic arg lives on the second wrap_value invocation.
    let entries: Vec<&serde_json::Value> = doc["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "call_entry")
        .collect();
    assert_eq!(entries[0]["function"].as_str(), Some("<toplevel>"));
    let wv_bool_args = entries[4]["args"].as_array().unwrap();
    assert_eq!(
        wv_bool_args[0]["value"]["text"].as_str(),
        Some("true"),
        "expected bool generic arg to decode as text=`true`"
    );
}

// ===========================================================================
// test_boolean_and_integers — bool ops, u8 + u128 arithmetic
// ===========================================================================

/// Records `flow_test::test_boolean_and_integers`.  Exercises `&&`,
/// `||`, `!`, u8 arithmetic (`200 + 55 = 255`), u128 arithmetic
/// (`1_000_000_000_000 + 2_000_000_000_000 = 3_000_000_000_000`), and
/// a boolean conditional yielding `status = 1`.
///
/// Note: the u128 sum `3_000_000_000_000` fits in i64 (max i64 ≈ 9.2e18),
/// so it would surface as a plain `Int { i: ... }` if the trace
/// preserved the binding.  In practice the Sui VM constant-folds the
/// u128 arithmetic away (see `int_set` assertion below).  The dedicated
/// `test_boolean_and_integers_u128_overflow_uses_bigint` sibling
/// exercises the spec-correct BigInt path on a synthetic NDJSON trace
/// where the u128 magnitude exceeds i64::MAX, confirming the recorder
/// emits `ValueRecord::BigInt` rather than truncating into `i64`.
#[test]
fn test_boolean_and_integers_via_ct_print_full() {
    let (doc, _) = record_and_dump_full(
        "test_boolean_and_integers_via_ct_print_full",
        "test_boolean_and_integers",
    );

    assert_metadata_program_is(&doc, "flow_test");
    assert_paths_contains_flow_test(&doc);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    // `<toplevel>` heads the table: it is the call tree's root, which
    // `start` registers before any function the recorder declares
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(functions, vec!["<toplevel>", "test_boolean_and_integers"]);

    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(1));
    // The `<toplevel>` frame counts as a call: `start` opens it at depth 0
    // as the call tree's root, before any call the recorder makes
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(counts["calls"].as_u64(), Some(2));
    assert_eq!(counts["io_events"].as_u64(), Some(0));

    // 1 step + 2 call_entry + 2 call_exit = 5 events.
    let events = doc["events"].as_array().expect("events array");
    // One of the call frames is `<toplevel>`, the call tree's root that
    // `start` opens at depth 0 and the recorder closes on exit
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(events.len(), 5);
    assert_step_indices_monotonic(&doc);

    // `<toplevel>` opens first: it is the call tree's root, which `start`
    // opens at depth 0 before any call the recorder makes
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            "<toplevel>".to_string(),
            "test_boolean_and_integers".to_string()
        ]
    );
    let exits = observed_exit_sequence(&doc);
    assert_eq!(exits[0].0, "test_boolean_and_integers");
    assert_eq!(exits[0].1["kind"].as_str(), Some("Void"));

    // ----- All canonical integer values must surface in vars -------------
    // Limitation (upstream Sui Move compiler, not the recorder): the
    // captured trace
    // (`flow_test__flow_test__test_boolean_and_integers.json.zst`) does
    // NOT contain any `U8` or `U128` values — the Sui Move compiler's
    // constant-folding + dead-code-elimination passes drop the
    // small_a/small_b/small_sum and big_a/big_b/big_sum let-bindings
    // because their results only feed `assert!` calls whose conditions
    // const-fold to `true`.  Concrete evidence: the compiler-emitted
    // debug info at
    //   `test-programs/move/flow_test/build/flow_test/debug_info/flow_test.json`
    // shows `function_map["18"].locals == ["%#1", "%#2", "%#3", "%#4",
    //   "and_result", "f", "not_result", "or_result", "t"]` —
    // none of the U8/U128 source bindings survive, and `status` itself
    // gets folded into one of the `%#N` compiler temps.  The only Int
    // that surfaces in the trace is the final `1` (the value bound to
    // the if-result temp for `let status: u64 = if (or_result &&
    // !and_result) { 1 } else { 0 }`).
    //
    // Three theoretically possible fixes, all outside the recorder's
    // current contract:
    //   (a) Re-record with a sui CLI built from source with the DCE +
    //       constant-folding passes disabled.  The Sui CLI is not
    //       Nix-packaged in this workspace, so this is blocked on
    //       workspace tooling.
    //   (b) Pull the `move-compiler` crate in and synthesise Write
    //       events for trivially-constant let-bindings via an AST-level
    //       evaluator.  This would import the entire Move VM into this
    //       crate's dependency tree and is far out of scope.
    //   (c) Document as an inherent VM limitation — which is what this
    //       comment does.
    //
    // The dedicated `test_boolean_and_integers_u128_overflow_uses_bigint`
    // sibling feeds a synthetic NDJSON to confirm the BigInt path
    // independently of this re-recording limitation.  Pin the shape so
    // any future capture-of-dead-bindings shows up here.
    let int_set: std::collections::BTreeSet<i64> =
        unique_int_pairs(&doc).into_iter().map(|(_, v)| v).collect();
    assert_eq!(
        int_set,
        std::collections::BTreeSet::from([1_i64]),
        "Only status=1 survives the Sui Move compiler's constant-folding \
         + DCE for this fixture; if more Int values now appear, extend \
         this assertion to require them"
    );

    // ----- Boolean typed-Bool values --------------------------------------
    // After the trace-writer-nim wrapper fix, Move bools surface as
    // typed `ValueRecord::Bool` (kind="Bool", b=true|false, text=...)
    // rather than the historical flattened-to-Raw `"true"`/`"false"`
    // strings. We keep the printed-form coalescer (`unique_raw_pairs`)
    // for the `t && f` derived bool textual checks AND assert on the
    // typed Bool shape so any regression toward Raw is loud.
    let raw_set: std::collections::BTreeSet<String> =
        unique_raw_pairs(&doc).into_iter().map(|(_, r)| r).collect();
    assert!(
        raw_set.contains("true"),
        "expected at least one `true` printed-form value; got {raw_set:?}"
    );
    assert!(
        raw_set.contains("false"),
        "expected at least one `false` printed-form value (from t && f); got {raw_set:?}"
    );
    let bool_set: std::collections::BTreeSet<bool> = unique_bool_pairs(&doc)
        .into_iter()
        .map(|(_, b)| b)
        .collect();
    assert!(
        bool_set.contains(&true),
        "expected at least one typed `Bool {{b:true,text:\"true\"}}` value; got {bool_set:?}"
    );
    assert!(
        bool_set.contains(&false),
        "expected at least one typed `Bool {{b:false,text:\"false\"}}` value (from t && f); got {bool_set:?}"
    );
}

/// Spec pin for u128 values that exceed `i64::MAX`: the recorder must
/// emit a `ValueRecord::BigInt` rather than truncating into an
/// `i64`-typed `ValueRecord::Int` (which would silently flip the sign
/// and lose the high bits).
///
/// The pre-recorded `flow_test::test_boolean_and_integers` fixture
/// shipped under `test-programs/move/flow_test/traces/` has the Sui
/// Move VM constant-folding the source's `let big_a/big_b/big_sum`
/// bindings before they reach the trace, and regenerating the
/// .json.zst requires the un-Nix-packaged `sui` CLI.  Until that
/// re-recording happens, this test feeds the converter a synthetic v3
/// NDJSON trace with a `U128` value of `18_000_000_000_000_000_000`
/// (≈ 2 × i64::MAX) and asserts the resulting CTFS bundle carries a
/// `BigInt`-kind ValueRecord with the full 128-bit big-endian
/// magnitude.
#[test]
fn test_boolean_and_integers_u128_overflow_uses_bigint() {
    let ct_print = require_ct_print("test_boolean_and_integers_u128_overflow_uses_bigint");

    // Synthetic v3 NDJSON: open a `test_u128` frame, push a U128 value
    // exceeding i64::MAX, write it into a local, then close the frame.
    // This is the exact shape Sui's `--trace-execution` would emit if
    // the constant-folder did not elide the `let big_sum: u128 = ...`
    // binding.
    //
    //   2^63 - 1  =  9_223_372_036_854_775_807   (= i64::MAX)
    //   18 * 1e18 = 18_000_000_000_000_000_000   (overflow, fits in u128)
    let big: u128 = 18_000_000_000_000_000_000u128;
    // Build the U128 Write effect by string-concatenation so the JSON
    // braces don't have to be escaped through `format!`'s grammar.
    let write_event = format!(
        r#"{{"Effect":{{"Write":{{"location":{{"Local":[1,0]}},"root_value_after_write":{{"RuntimeValue":{{"value":{{"type":"U128","value":{}}}}}}}}}}}}}"#,
        big
    );
    let ndjson = [
        r#"{"version":3}"#,
        r#"{"OpenFrame":{"frame":{"frame_id":1,"function_name":"test_u128","module":{"address":"0x0","name":"flow_test"},"type_instantiation":[],"parameters":[],"return_types":[],"locals_types":[{"type_":"u128"}],"is_native":false},"gas_left":1000000}}"#,
        r#"{"Instruction":{"type_parameters":[],"pc":0,"gas_left":999990,"instruction":"LdU128"}}"#,
        write_event.as_str(),
        r#"{"CloseFrame":{"frame_id":1,"return_":[],"gas_left":999980}}"#,
    ]
    .join("\n");

    let source_path = flow_test_source();
    let tmp_dir = tempfile::TempDir::new().expect("tempdir");
    let out_dir = tmp_dir.path().join("ct-out");

    converter::convert_trace(
        ndjson.as_bytes(),
        &SourceMapResolver::empty(),
        &source_path,
        &out_dir,
    )
    .expect("convert_trace should succeed for synthetic u128 NDJSON");

    let ct_files: Vec<_> = std::fs::read_dir(&out_dir)
        .expect("read out_dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "ct"))
        .collect();
    assert!(
        !ct_files.is_empty(),
        "expected a .ct container in {}",
        out_dir.display()
    );

    let output = Command::new(&ct_print)
        .args(["--full", "--strip-paths"])
        .arg(&ct_files[0])
        .output()
        .expect("failed to spawn ct-print");
    assert!(
        output.status.success(),
        "ct-print --full should succeed; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let doc: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("ct-print --full should emit valid JSON");

    // Walk every step event's `vars` array and look for a BigInt-kind
    // value whose decoded magnitude matches `big`.  ct-print's `--full`
    // pretty-printer emits `BigInt` payloads as
    //   { "kind": "BigInt", "b": "<base64 BE>", "negative": <bool>, "type_id": <u32> }
    let mut found = false;
    for ev in doc["events"].as_array().expect("events array") {
        if ev["kind"] != "step" {
            continue;
        }
        for v in ev["vars"].as_array().cloned().unwrap_or_default() {
            let value = &v["value"];
            if value["kind"].as_str() != Some("BigInt") {
                continue;
            }
            assert_eq!(
                value["negative"].as_bool(),
                Some(false),
                "u128 BigInt must be non-negative; got {value}"
            );
            let b64 = value["b"]
                .as_str()
                .expect("BigInt.b must be a base64 string");
            let bytes = base64_decode(b64).expect("BigInt.b must decode as base64");
            assert!(
                !bytes.is_empty(),
                "BigInt.b must carry at least one byte for non-zero magnitudes"
            );
            // Reconstruct the magnitude as u128 from big-endian bytes.
            let mut magnitude: u128 = 0;
            for byte in &bytes {
                magnitude = (magnitude << 8) | (*byte as u128);
            }
            assert_eq!(
                magnitude, big,
                "BigInt.b must encode the full u128 magnitude {big} (got {magnitude} from \
                 bytes={bytes:?})"
            );
            found = true;
            break;
        }
        if found {
            break;
        }
    }
    assert!(
        found,
        "expected a `ValueRecord::BigInt` in the step vars carrying {big}; \
         got events={}",
        serde_json::to_string_pretty(&doc["events"]).unwrap_or_default()
    );

    drop(tmp_dir);
}

// ===========================================================================
// Aptos construct shapes over hand-written NDJSON.
//
// `test_resources_*`, `test_signer_*` and `test_table_*` feed the converter
// NDJSON written by hand in the shape of an Aptos transaction (global
// storage, `&signer`, `0x1::table`). They are NOT recordings: no tracer
// available to this repository records an Aptos execution in the Move trace
// format, and the Sui toolchain cannot compile these programs (Sui has no
// global storage and no `signer`). They pin how the converter maps those
// value shapes, not what a VM produces; the programs they are modelled on
// live under `test-programs/move/aptos_constructs/`. The construct tests
// over real recordings are in `tests/test_construct_coverage.rs`.
// ===========================================================================

/// Converts the hand-written NDJSON `flow_test__flow_test__test_resources` (not a
/// recording; see the section note above).
///
/// Resources (structs with the `key` ability) are Move's defining
/// feature.  Pins the recorder's typed `Struct` payloads for a `Coin`
/// resource through its full lifecycle: mint -> &Coin borrow ->
/// destructure-via-burn.  The `Coin` struct's owned type-id is stable
/// across all three call_exit events because the converter ensures
/// per-struct-name TypeIds are registered lazily once.
#[test]
fn test_resources_test_via_ct_print_full() {
    let (doc, _) = record_and_dump_full_with_source(
        "test_resources_test_via_ct_print_full",
        "test_resources",
        aptos_construct_source("resources_test"),
    );

    assert_metadata_program_is(&doc, "resources_test");

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    // `<toplevel>` heads the table: it is the call tree's root, which
    // `start` registers before any function the recorder declares
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(
        functions,
        vec!["<toplevel>", "test_resources", "mint", "balance", "burn"]
    );

    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(1));
    // The `<toplevel>` frame counts as a call: `start` opens it at depth 0
    // as the call tree's root, before any call the recorder makes
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(counts["calls"].as_u64(), Some(5));
    assert_eq!(counts["io_events"].as_u64(), Some(0));

    // 1 step + 4 call_entry + 4 call_exit = 9 events.
    let events = doc["events"].as_array().expect("events array");
    // One of the call frames is `<toplevel>`, the call tree's root that
    // `start` opens at depth 0 and the recorder closes on exit
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(events.len(), 11);
    assert_step_indices_monotonic(&doc);

    // `<toplevel>` opens first: it is the call tree's root, which `start`
    // opens at depth 0 before any call the recorder makes
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            "<toplevel>".to_string(),
            "test_resources".to_string(),
            "mint".to_string(),
            "balance".to_string(),
            "burn".to_string(),
        ],
    );

    let exits = observed_exit_sequence(&doc);
    // `<toplevel>` closes last: it is the call tree's root, which `start`
    // opens at depth 0, so every other frame unwinds inside it
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(exits.len(), 5);

    // Exits run by `last_step_id` ascending, then `call_key` descending —
    // the spec's tie-break, and the whole of the order here because every
    // call in this recording reports `last_step_id` 0 (trace-events.md,
    // §"Assembling an event stream: storage order is not event order").
    // Descending `call_key` is the reverse of the entry order: the last
    // helper called exits first, and `<toplevel>` (call_key 0) exits last.
    // mint(1, 100) -> Coin { id: 1, balance: 100 } (typed Struct)
    assert_eq!(exits[2].0, "mint");
    let mint_rv = &exits[2].1;
    assert_eq!(mint_rv["kind"].as_str(), Some("Struct"));
    let mint_fields = mint_rv["field_values"]
        .as_array()
        .expect("Struct.field_values");
    assert_eq!(mint_fields.len(), 2, "Coin has two fields (id, balance)");
    assert_eq!(mint_fields[0]["kind"].as_str(), Some("Int"));
    assert_eq!(mint_fields[0]["i"].as_i64(), Some(1));
    assert_eq!(mint_fields[1]["kind"].as_str(), Some("Int"));
    assert_eq!(mint_fields[1]["i"].as_i64(), Some(100));
    let coin_type_id = mint_rv["type_id"].as_u64().expect("Struct.type_id");

    // balance(&coin) -> Int(100) (read through ref)
    assert_eq!(exits[1].0, "balance");
    assert_eq!(exits[1].1["kind"].as_str(), Some("Int"));
    assert_eq!(exits[1].1["i"].as_i64(), Some(100));

    // burn(coin) -> Int(100) (consumed via destructure)
    assert_eq!(exits[0].0, "burn");
    assert_eq!(exits[0].1["kind"].as_str(), Some("Int"));
    assert_eq!(exits[0].1["i"].as_i64(), Some(100));

    // test_resources -> Void (toplevel Return, closes last).
    assert_eq!(exits[3].0, "test_resources");
    assert_eq!(exits[3].1["kind"].as_str(), Some("Void"));

    // ----- The `&Coin` arg to balance() is a Reference wrapping a Struct ---
    // entries[0]=<toplevel>, entries[1]=test_resources, entries[2]=mint,
    // entries[3]=balance, entries[4]=burn (entry order).
    let entries: Vec<&serde_json::Value> = doc["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "call_entry")
        .collect();
    let bal_arg0 = &entries[3]["args"][0]["value"];
    assert_eq!(bal_arg0["kind"].as_str(), Some("Reference"));
    assert_eq!(
        bal_arg0["mutable"].as_bool(),
        Some(false),
        "balance takes &Coin (immutable)",
    );
    let bal_deref = &bal_arg0["dereferenced"];
    assert_eq!(bal_deref["kind"].as_str(), Some("Struct"));
    assert_eq!(
        bal_deref["type_id"].as_u64(),
        Some(coin_type_id),
        "the &Coin pointee must share the Coin struct type id from mint's return",
    );
    let bal_fields = bal_deref["field_values"].as_array().expect("fields");
    assert_eq!(bal_fields[0]["i"].as_i64(), Some(1));
    assert_eq!(bal_fields[1]["i"].as_i64(), Some(100));

    // ----- The `Coin` typed-Struct shape must surface in the merged step --
    let struct_lists = collect_struct_int_lists(&doc);
    assert!(
        struct_lists.contains(&vec![1_i64, 100]),
        "expected Coin {{ id: 1, balance: 100 }} as typed Struct fields; got {struct_lists:?}",
    );
}

/// Decode the standard base64 alphabet (no URL-safe variant) into raw
/// bytes.  We open-code this rather than pulling in the `base64`
/// crate because the test only needs to round-trip a single field
/// emitted by ct-print's `--full` pretty-printer.
fn base64_decode(s: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for &c in bytes {
        if c == b'=' || c.is_ascii_whitespace() {
            continue;
        }
        let v = val(c)?;
        buf = (buf << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}

/// Converts the hand-written NDJSON `flow_test__flow_test__test_signer` (not a
/// recording; see the section note above).
///
/// Pins the recorder's surface for the canonical Aptos access-check
/// pattern: `authorize(admin: &signer, target: address): bool` calls
/// `signer::address_of(admin)` and compares the result against a
/// hard-coded admin constant.  The `&signer` parameter must surface as
/// a typed `ValueRecord::Reference { mutable: false, .. }` whose
/// dereferenced pointee is a typed `Signer` `ValueRecord::Struct`
/// carrying a single `address` field, the address-of native return
/// must surface as a typed `ValueRecord::String` (the recorder's
/// canonical address shape), and the boolean comparison verdict must
/// surface as a typed `ValueRecord::Bool`.
#[test]
fn test_signer_test_via_ct_print_full() {
    let (doc, _) = record_and_dump_full_with_source(
        "test_signer_test_via_ct_print_full",
        "test_signer",
        aptos_construct_source("signer_test"),
    );

    assert_metadata_program_is(&doc, "signer_test");

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    // `<toplevel>` heads the table: it is the call tree's root, which
    // `start` registers before any function the recorder declares
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    // `address_of` is another module's function: `signer::address_of`.
    assert_eq!(
        functions,
        vec!["<toplevel>", "authorize", "signer::address_of"]
    );

    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(1));
    // The `<toplevel>` frame counts as a call: `start` opens it at depth 0
    // as the call tree's root, before any call the recorder makes
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(counts["calls"].as_u64(), Some(3));
    // The NDJSON marks the framework callees `is_native`; each such call
    // is announced by a `MoveCallVisibility` event reading `native`.
    assert_eq!(counts["io_events"].as_u64(), Some(1));
    let io: Vec<&serde_json::Value> = doc["events"]
        .as_array()
        .expect("events array")
        .iter()
        .filter(|e| e["kind"] == "io")
        .collect();
    assert!(
        io.iter()
            .all(|e| e["metadata"] == "MoveCallVisibility" && e["text"] == "native"),
        "{io:?}"
    );

    // 1 step + 3 call_entry + 3 call_exit + 1 io = 8 events.
    let events = doc["events"].as_array().expect("events array");
    // One of the call frames is `<toplevel>`, the call tree's root that
    // `start` opens at depth 0 and the recorder closes on exit
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(events.len(), 8);
    assert_step_indices_monotonic(&doc);

    // `<toplevel>` opens first: it is the call tree's root, which `start`
    // opens at depth 0 before any call the recorder makes
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            "<toplevel>".to_string(),
            "authorize".to_string(),
            "signer::address_of".to_string()
        ],
    );

    // ----- authorize takes (admin: &signer, target: address) -------------
    let entries: Vec<&serde_json::Value> = events
        .iter()
        .filter(|e| e["kind"] == "call_entry")
        .collect();
    // Entry order: entries[0]=<toplevel>, entries[1]=authorize,
    // entries[2]=address_of (called by authorize internally).  Index 0 is
    // the call tree's root that `start` opens at depth 0
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    let authorize_args = entries[1]["args"].as_array().expect("authorize args");
    assert_eq!(
        authorize_args.len(),
        2,
        "authorize takes (&signer, address)"
    );

    // arg0: &signer -> Reference (immutable) wrapping a typed Signer struct.
    let signer_arg = &authorize_args[0]["value"];
    assert_eq!(signer_arg["kind"].as_str(), Some("Reference"));
    assert_eq!(signer_arg["mutable"].as_bool(), Some(false));
    let signer_pointee = &signer_arg["dereferenced"];
    assert_eq!(
        signer_pointee["kind"].as_str(),
        Some("Struct"),
        "&signer's dereferenced pointee must be a typed Signer Struct",
    );
    let signer_fields = signer_pointee["field_values"]
        .as_array()
        .expect("Signer.field_values");
    assert_eq!(
        signer_fields.len(),
        1,
        "Signer carries a single address field"
    );
    assert_eq!(signer_fields[0]["kind"].as_str(), Some("String"));
    assert_eq!(signer_fields[0]["text"].as_str(), Some("0xA11CE"));

    // arg1: address `target` -> typed String (the recorder's address shape).
    let target_arg = &authorize_args[1]["value"];
    assert_eq!(target_arg["kind"].as_str(), Some("String"));
    assert_eq!(target_arg["text"].as_str(), Some("0xBEEF"));

    // ----- address_of(admin) takes the same &signer pointee ------------
    // entries[2], not [1]: entries[0] is `<toplevel>` and entries[1] is
    // `authorize`.
    let address_of_args = entries[2]["args"].as_array().expect("address_of args");
    assert_eq!(address_of_args.len(), 1);
    let inner_signer = &address_of_args[0]["value"];
    assert_eq!(inner_signer["kind"].as_str(), Some("Reference"));
    assert_eq!(inner_signer["mutable"].as_bool(), Some(false));
    assert_eq!(
        inner_signer["dereferenced"]["field_values"][0]["text"].as_str(),
        Some("0xA11CE"),
    );

    // ----- Return values (LIFO close order) ------------------------------
    // address_of is called from inside authorize (the entry function
    // here — this fixture has no synthetic outer test frame), so the
    // inner address_of frame closes first and authorize closes last.
    let exits = observed_exit_sequence(&doc);
    // One frame more than the recorder's own: `<toplevel>` roots the call
    // tree at depth 0, opened by `start`
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(exits.len(), 3);

    // address_of returns the admin address as a typed String.
    assert_eq!(exits[0].0, "signer::address_of");
    assert_eq!(exits[0].1["kind"].as_str(), Some("String"));
    assert_eq!(exits[0].1["text"].as_str(), Some("0xA11CE"));

    // authorize returns the boolean comparison verdict — true.
    assert_eq!(exits[1].0, "authorize");
    assert_eq!(exits[1].1["kind"].as_str(), Some("Bool"));
    assert_eq!(exits[1].1["b"].as_bool(), Some(true));
    assert_eq!(exits[1].1["text"].as_str(), Some("true"));

    // ----- The target address and the verdict surface on the step ------
    // This module has no compiler debug info in the package build (only
    // the `flow_test` module does), so no PC resolves to a source line and
    // the run is the single step `start` opens.  Every value the converter
    // registers after it is staged onto that step: staged values attach to
    // the next step, and those still staged when the recording ends attach
    // to the last one (trace-events.md, "Recorder Integration — Staging
    // Values").  The step therefore carries each binding in write order.
    // `target` surfaces as `arg1`, `signer::address_of(admin)` as the
    // `sender` binding (local_2), and the `sender == ADMIN` verdict as the
    // `stack_top` snapshot and then its binding (local_3).
    let raws = unique_raw_pairs(&doc);
    assert_eq!(
        raws,
        vec![
            ("arg1".to_string(), "0xBEEF".to_string()),
            ("local_2".to_string(), "0xA11CE".to_string()),
            ("stack_top".to_string(), "true".to_string()),
            ("local_3".to_string(), "true".to_string()),
        ]
    );
    let bools = unique_bool_pairs(&doc);
    assert_eq!(
        bools,
        vec![
            ("stack_top".to_string(), true),
            ("local_3".to_string(), true)
        ]
    );
}

/// Converts the hand-written NDJSON `flow_test__flow_test__test_table` (not a
/// recording; see the section note above).
///
/// Pins the recorder's surface for the canonical Aptos table trio:
/// `table::new()`, `table::add(&mut t, k, v)`, `table::borrow(&t, k)`,
/// `table::contains(&t, k)`.  Each call surfaces as a balanced
/// Call/Return pair; the `Table<address,u64>` struct surfaces as a
/// typed `ValueRecord::Struct` with its single `handle: address` field
/// captured as a `ValueRecord::String`; and the contained values
/// surface with their declared runtime type — `Int` for the `u64`
/// payload, `Bool` for the membership predicate.  The recorder also
/// registers `Table<address,u64>` as a parameterised struct key in the
/// type table so the type-args distinguish `Table<address,u64>` from
/// any other `Table<K,V>` instantiation.
#[test]
fn test_table_test_via_ct_print_full() {
    let (doc, _) = record_and_dump_full_with_source(
        "test_table_test_via_ct_print_full",
        "test_table",
        aptos_construct_source("table_test"),
    );

    assert_metadata_program_is(&doc, "table_test");

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    // `<toplevel>` heads the table: it is the call tree's root, which
    // `start` registers before any function the recorder declares
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(
        functions,
        vec![
            "<toplevel>",
            "test_table",
            "table::new",
            "table::add",
            "table::borrow",
            "table::contains"
        ],
    );

    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(1));
    // The `<toplevel>` frame counts as a call: `start` opens it at depth 0
    // as the call tree's root, before any call the recorder makes
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(counts["calls"].as_u64(), Some(6));
    // The NDJSON marks the framework callees `is_native`; each such call
    // is announced by a `MoveCallVisibility` event reading `native`.
    assert_eq!(counts["io_events"].as_u64(), Some(4));
    let io: Vec<&serde_json::Value> = doc["events"]
        .as_array()
        .expect("events array")
        .iter()
        .filter(|e| e["kind"] == "io")
        .collect();
    assert!(
        io.iter()
            .all(|e| e["metadata"] == "MoveCallVisibility" && e["text"] == "native"),
        "{io:?}"
    );

    // 1 step + 6 call_entry + 6 call_exit + 4 io = 17 events.
    let events = doc["events"].as_array().expect("events array");
    // One of the call frames is `<toplevel>`, the call tree's root that
    // `start` opens at depth 0 and the recorder closes on exit
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(events.len(), 17);
    assert_step_indices_monotonic(&doc);

    // Entry order: outer test entry first, then each helper.
    // `<toplevel>` opens first: it is the call tree's root, which `start`
    // opens at depth 0 before any call the recorder makes
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            "<toplevel>".to_string(),
            "test_table".to_string(),
            "table::new".to_string(),
            "table::add".to_string(),
            "table::borrow".to_string(),
            "table::contains".to_string(),
        ],
    );

    // ----- Table<address,u64> registers as a parameterised struct key ---
    let types: Vec<&str> = doc["types"]
        .as_array()
        .expect("types array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    types
        .iter()
        .position(|t| *t == "Table<address,u64>")
        .unwrap_or_else(|| panic!("expected Table<address,u64> in the type table; got {types:?}"));

    // ----- Each table::* call's args -------------------------------------
    // Entry order: entries[0]=<toplevel>, [1]=test_table, [2]=new, [3]=add,
    // [4]=borrow, [5]=contains.  `<toplevel>` is entries[0] — the call tree's root, which `start` opens
    // at depth 0 before any call the recorder makes (trace-events.md,
    // "Recorder Integration — Starting a Recording").
    let entries: Vec<&serde_json::Value> = events
        .iter()
        .filter(|e| e["kind"] == "call_entry")
        .collect();

    // ----- table::add(&mut entries, addr1, 100u64) -----------------------
    let add_args = entries[3]["args"].as_array().expect("add args");
    assert_eq!(add_args.len(), 3, "table::add takes 3 args");
    let add_arg0 = &add_args[0]["value"];
    assert_eq!(add_arg0["kind"].as_str(), Some("Reference"));
    assert_eq!(add_arg0["mutable"].as_bool(), Some(true));
    let table_pointee = &add_arg0["dereferenced"];
    assert_eq!(table_pointee["kind"].as_str(), Some("Struct"));
    let table_fields = table_pointee["field_values"]
        .as_array()
        .expect("Table.field_values");
    assert_eq!(table_fields.len(), 1, "Table {{ handle: address }}");
    assert_eq!(table_fields[0]["kind"].as_str(), Some("String"));
    assert_eq!(table_fields[0]["text"].as_str(), Some("0xCAFE"));
    let table_type_id = table_pointee["type_id"]
        .as_u64()
        .expect("Table<address,u64> type_id");
    assert_eq!(add_args[1]["value"]["kind"].as_str(), Some("String"));
    assert_eq!(add_args[1]["value"]["text"].as_str(), Some("0xAB"));
    assert_eq!(add_args[2]["value"]["kind"].as_str(), Some("Int"));
    assert_eq!(add_args[2]["value"]["i"].as_i64(), Some(100));

    // ----- table::borrow(&entries, addr1) --------------------------------
    let borrow_args = entries[4]["args"].as_array().expect("borrow args");
    assert_eq!(borrow_args.len(), 2);
    assert_eq!(borrow_args[0]["value"]["kind"].as_str(), Some("Reference"));
    assert_eq!(borrow_args[0]["value"]["mutable"].as_bool(), Some(false));
    assert_eq!(
        borrow_args[0]["value"]["dereferenced"]["type_id"].as_u64(),
        Some(table_type_id),
        "the &Table arg to borrow must share the Table<address,u64> type id",
    );
    assert_eq!(borrow_args[1]["value"]["text"].as_str(), Some("0xAB"));

    // ----- table::contains(&entries, addr1) ------------------------------
    let contains_args = entries[5]["args"].as_array().expect("contains args");
    assert_eq!(contains_args.len(), 2);
    assert_eq!(
        contains_args[0]["value"]["kind"].as_str(),
        Some("Reference")
    );
    assert_eq!(contains_args[0]["value"]["mutable"].as_bool(), Some(false));
    assert_eq!(
        contains_args[0]["value"]["dereferenced"]["type_id"].as_u64(),
        Some(table_type_id),
        "the &Table arg to contains must share the Table<address,u64> type id",
    );

    // ----- Return values (LIFO close order) ------------------------------
    // The four table helpers are direct children of the test entry
    // Exits run by `last_step_id` ascending, then `call_key` descending —
    // the spec's tie-break, and the whole of the order here because every
    // call in this recording reports `last_step_id` 0 (trace-events.md,
    // §"Assembling an event stream: storage order is not event order").
    // Descending `call_key` is the reverse of the entry order: the last
    // helper called exits first, and `<toplevel>` (call_key 0) exits last.
    assert_call_exit_order_conforms(&doc);
    let exits = observed_exit_sequence(&doc);
    // `<toplevel>` closes last: it is the call tree's root, which `start`
    // opens at depth 0, so every other frame unwinds inside it
    // (trace-events.md, "Recorder Integration — Starting a Recording").
    assert_eq!(exits.len(), 6);

    // table::new returns the freshly-minted Table<address,u64> struct.
    assert_eq!(exits[3].0, "table::new");
    let new_rv = &exits[3].1;
    assert_eq!(new_rv["kind"].as_str(), Some("Struct"));
    assert_eq!(
        new_rv["type_id"].as_u64(),
        Some(table_type_id),
        "table::new's return value must register as Table<address,u64>",
    );
    let new_fields = new_rv["field_values"]
        .as_array()
        .expect("Table.field_values");
    assert_eq!(new_fields.len(), 1);
    assert_eq!(new_fields[0]["kind"].as_str(), Some("String"));
    assert_eq!(new_fields[0]["text"].as_str(), Some("0xCAFE"));

    // table::add returns Void.
    assert_eq!(exits[2].0, "table::add");
    assert_eq!(exits[2].1["kind"].as_str(), Some("Void"));

    // table::borrow returns &u64 (Reference whose pointee is Int 100).
    assert_eq!(exits[1].0, "table::borrow");
    let borrow_rv = &exits[1].1;
    assert_eq!(borrow_rv["kind"].as_str(), Some("Reference"));
    assert_eq!(borrow_rv["mutable"].as_bool(), Some(false));
    assert_eq!(borrow_rv["dereferenced"]["kind"].as_str(), Some("Int"));
    assert_eq!(borrow_rv["dereferenced"]["i"].as_i64(), Some(100));

    // table::contains returns the membership verdict as a typed Bool.
    assert_eq!(exits[0].0, "table::contains");
    assert_eq!(exits[0].1["kind"].as_str(), Some("Bool"));
    assert_eq!(exits[0].1["b"].as_bool(), Some(true));
    assert_eq!(exits[0].1["text"].as_str(), Some("true"));

    // test_table -> Void (the outermost user frame, closes last before
    // `<toplevel>`).
    assert_eq!(exits[4].0, "test_table");
    assert_eq!(exits[4].1["kind"].as_str(), Some("Void"));

    // ----- Step vars ---------------------------------------------------
    // This module has no compiler debug info in the package build (only
    // the `flow_test` module does), so no PC resolves to a source line and
    // the run is the single step `start` opens.  Every value the converter
    // registers after it is staged onto that step: staged values attach to
    // the next step, and those still staged when the recording ends attach
    // to the last one (trace-events.md, "Recorder Integration — Staging
    // Values").  The step therefore carries each binding in write order.
    // The `add` value argument surfaces as `arg2`, the borrow-deref `v` as
    // local_2, and the `contains` verdict `present` as local_3.
    let ints = unique_int_pairs(&doc);
    assert_eq!(
        ints,
        vec![("arg2".to_string(), 100), ("local_2".to_string(), 100)]
    );
    let bools = unique_bool_pairs(&doc);
    assert_eq!(bools, vec![("local_3".to_string(), true)]);
}
