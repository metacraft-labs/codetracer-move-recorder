//! Behaviour the converter promises for hand-written Move v3 traces:
//! step placement around calls, the event-log rows it derives from frames,
//! execution errors and PTB commands, and the exact value records it
//! produces at integer, reference and type-name boundaries.
//!
//! Each test drives the public conversion API with a synthetic NDJSON
//! trace and asserts on what a consumer of the trace sees.

mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use codetracer_trace_types::{EventLogKind, TraceLowLevelEvent, ValueRecord};
use codetracer_trace_writer_nim::non_streaming_trace_writer::NonStreamingTraceWriter;

use codetracer_move_recorder::converter::{self, ConverterOptions, MoveChain};
use codetracer_move_recorder::move_types::ModuleId;
use codetracer_move_recorder::source_map::SourceMapResolver;

/// The Nim runtime behind the bundle writer is process-global; tests that
/// write a bundle run one at a time.
static NIM_TEST_LOCK: Mutex<()> = Mutex::new(());

const HEADER: &str = r#"{"version":3}"#;

fn open(frame_id: u64, address: &str, module: &str, function: &str) -> String {
    open_with(frame_id, address, module, function, "[]", "")
}

/// An `OpenFrame` with explicit parameters (a JSON array) and extra frame
/// fields (`,"key":value` pairs, or empty).
fn open_with(
    frame_id: u64,
    address: &str,
    module: &str,
    function: &str,
    parameters: &str,
    extra: &str,
) -> String {
    format!(
        r#"{{"OpenFrame":{{"frame":{{"frame_id":{frame_id},"function_name":"{function}","module":{{"address":"{address}","name":"{module}"}},"type_instantiation":[],"parameters":{parameters},"return_types":[],"locals_types":[],"is_native":false{extra}}},"gas_left":1000}}}}"#
    )
}

fn close(frame_id: u64) -> String {
    close_with(frame_id, "[]")
}

fn close_with(frame_id: u64, return_values: &str) -> String {
    format!(r#"{{"CloseFrame":{{"frame_id":{frame_id},"return_":{return_values},"gas_left":1}}}}"#)
}

fn instr(pc: u64, op: &str) -> String {
    format!(
        r#"{{"Instruction":{{"type_parameters":[],"pc":{pc},"gas_left":900,"instruction":"{op}"}}}}"#
    )
}

fn external(payload: &str) -> String {
    format!(r#"{{"External":{payload}}}"#)
}

fn ndjson(lines: &[String]) -> String {
    std::iter::once(HEADER.to_string())
        .chain(lines.iter().cloned())
        .collect::<Vec<_>>()
        .join("\n")
}

fn convert_with(
    trace: &str,
    source_map: &SourceMapResolver,
    options: ConverterOptions,
) -> Vec<TraceLowLevelEvent> {
    let mut writer = NonStreamingTraceWriter::new("contract.move", &[]);
    converter::convert_trace_into_writer_with_options(
        trace.as_bytes(),
        source_map,
        Path::new("contract.move"),
        &mut writer,
        options,
    )
    .expect("conversion succeeds");
    writer.events
}

fn convert(trace: &str) -> Vec<TraceLowLevelEvent> {
    convert_with(
        trace,
        &SourceMapResolver::empty(),
        ConverterOptions::default(),
    )
}

fn step_lines(events: &[TraceLowLevelEvent]) -> Vec<i64> {
    events
        .iter()
        .filter_map(|e| match e {
            TraceLowLevelEvent::Step(s) => Some(s.line.0),
            _ => None,
        })
        .collect()
}

/// The content of every special event whose metadata tag is `tag`.
fn tagged(events: &[TraceLowLevelEvent], tag: &str) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            TraceLowLevelEvent::Event(r) if r.metadata == tag => Some(r.content.clone()),
            _ => None,
        })
        .collect()
}

/// `(name, line)` of every function the trace registered.
fn functions(events: &[TraceLowLevelEvent]) -> Vec<(String, i64)> {
    events
        .iter()
        .filter_map(|e| match e {
            TraceLowLevelEvent::Function(f) => Some((f.name.clone(), f.line.0)),
            _ => None,
        })
        .collect()
}

/// Every recorded variable value with its name, in emission order.
fn values(events: &[TraceLowLevelEvent]) -> Vec<(String, ValueRecord)> {
    let names: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            TraceLowLevelEvent::VariableName(n) => Some(n.clone()),
            _ => None,
        })
        .collect();
    events
        .iter()
        .filter_map(|e| match e {
            TraceLowLevelEvent::Value(v) => Some((names[v.variable_id.0].clone(), v.value.clone())),
            _ => None,
        })
        .collect()
}

/// The value of the only `stack_top` push in the trace.
fn pushed(events: &[TraceLowLevelEvent]) -> ValueRecord {
    let pushes: Vec<ValueRecord> = values(events)
        .into_iter()
        .filter(|(n, _)| n == "stack_top")
        .map(|(_, v)| v)
        .collect();
    assert_eq!(pushes.len(), 1, "{pushes:?}");
    pushes.into_iter().next().unwrap()
}

/// The return values of every `Return` record, outermost frame last.
fn returns(events: &[TraceLowLevelEvent]) -> Vec<ValueRecord> {
    events
        .iter()
        .filter_map(|e| match e {
            TraceLowLevelEvent::Return(r) => Some(r.return_value.clone()),
            _ => None,
        })
        .collect()
}

/// Convert a trace whose only frame pushes `value` (a SerializableMoveValue
/// JSON object) and return the recorded value.
fn push_one(value: &str) -> ValueRecord {
    let trace = ndjson(&[
        open(1, "0x0", "m", "f"),
        instr(0, "LD"),
        format!(r#"{{"Effect":{{"Push":{{"RuntimeValue":{{"value":{value}}}}}}}}}"#),
        close(1),
    ]);
    pushed(&convert(&trace))
}

// ---------------------------------------------------------------------------
// Parsing and entry
// ---------------------------------------------------------------------------

#[test]
fn blank_and_whitespace_lines_between_trace_events_are_skipped() {
    let trace = [
        HEADER.to_string(),
        String::new(),
        open(1, "0x0", "m", "f"),
        "   ".to_string(),
        instr(0, "RET"),
        String::new(),
        close(1),
        String::new(),
    ]
    .join("\n");
    let events = convert(&trace);
    assert!(
        functions(&events).iter().any(|(n, _)| n == "f"),
        "{:?}",
        functions(&events)
    );
}

#[test]
fn with_no_resolvable_line_the_trace_starts_on_the_listing_and_its_function_on_line_one() {
    // The entry step stands at the first instruction, on the trace listing
    // (line 5: two comment lines, a blank line, `fun f`); a function's own
    // line is unknown there and stays 1.
    let trace = ndjson(&[open(1, "0x0", "m", "f"), instr(0, "RET"), close(1)]);
    let events = convert(&trace);
    assert_eq!(
        functions(&events),
        vec![("<toplevel>".to_string(), 5), ("f".to_string(), 1)]
    );
}

// ---------------------------------------------------------------------------
// Steps around calls
// ---------------------------------------------------------------------------

#[test]
fn a_caller_resuming_on_the_line_its_callee_ended_on_gets_a_fresh_step() {
    // Recursion and same-line helpers return to the line they left: the
    // return must still land on a step in the caller.
    let source_map = SourceMapResolver::from_entries(vec![
        ("m".to_string(), 0, "contract.move".to_string(), 10),
        ("m".to_string(), 1, "contract.move".to_string(), 10),
    ]);
    let trace = ndjson(&[
        open(1, "0x0", "m", "f"),
        instr(0, "CALL"),
        open(2, "0x0", "m", "f"),
        instr(0, "RET"),
        close(2),
        instr(1, "RET"),
        close(1),
    ]);
    let events = convert_with(&trace, &source_map, ConverterOptions::default());
    // The entry step (line 10) is the trace start's, not in this list;
    // then the caller's own first step, the callee's line and the
    // caller's resumed line.
    assert_eq!(step_lines(&events), vec![10, 10, 10]);
}

// ---------------------------------------------------------------------------
// Event-log rows derived from frames
// ---------------------------------------------------------------------------

#[test]
fn only_a_non_empty_visibility_tag_is_announced() {
    let trace = ndjson(&[
        open_with(1, "0x0", "m", "f", "[]", r#","visibility":"""#),
        open_with(
            2,
            "0x0",
            "m",
            "g",
            "[]",
            r#","visibility":"public(package)""#,
        ),
        close(2),
        close(1),
    ]);
    assert_eq!(
        tagged(&convert(&trace), "MoveCallVisibility"),
        vec!["public(package)".to_string()]
    );
}

#[test]
fn the_test_entry_row_names_the_toplevel_module_and_function_once() {
    let trace = ndjson(&[
        open(1, "0x0", "my_module", "my_test"),
        open(2, "0x0", "my_module", "helper"),
        close(2),
        close(1),
    ]);
    let events = convert_with(
        &trace,
        &SourceMapResolver::empty(),
        ConverterOptions::default().with_test_entry_event(),
    );
    assert_eq!(
        tagged(&events, "MoveTestEntry"),
        vec!["my_module::my_test".to_string()]
    );
}

#[test]
fn a_cross_module_user_call_is_qualified_for_every_spelling_of_address_zero() {
    for address in [
        "0x0",
        "0x00",
        "0000000000000000000000000000000000000000000000000000000000000000",
    ] {
        let trace = ndjson(&[
            open(1, "0x0", "main_mod", "run"),
            open(2, address, "other_mod", "helper"),
            close(2),
            close(1),
        ]);
        let names: Vec<String> = functions(&convert(&trace))
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert!(
            names.contains(&"other_mod::helper".to_string()),
            "callee at {address}: {names:?}"
        );
    }
}

#[test]
fn an_aptos_handle_event_reports_its_message_once() {
    // `0x1::event::write_to_event_store<T>(guid, count, msg)`: the message
    // is the last parameter.
    let guid = r#"{"RuntimeValue":{"value":{"type":"Struct","value":{"type_":{"name":"GUID"},"fields":[["id",{"type":"U64","value":7}]]}}}}"#;
    let count = r#"{"RuntimeValue":{"value":{"type":"U64","value":3}}}"#;
    let msg = r#"{"RuntimeValue":{"value":{"type":"Struct","value":{"type_":{"name":"Deposit"},"fields":[["amount",{"type":"U64","value":500}]]}}}}"#;
    let trace = ndjson(&[
        open(1, "0x1", "coin", "deposit"),
        open_with(
            2,
            "0x1",
            "event",
            "write_to_event_store",
            &format!("[{guid},{count},{msg}]"),
            "",
        ),
        close(2),
        close(1),
    ]);
    let events = convert_with(
        &trace,
        &SourceMapResolver::empty(),
        ConverterOptions::default().with_chain(MoveChain::Aptos),
    );
    assert_eq!(
        tagged(&events, "MoveEvent"),
        vec![r#"{"fields":{"amount":500},"struct":"Deposit"}"#.to_string()]
    );
}

#[test]
fn a_sui_event_payload_keeps_wide_integers_numeric_and_variant_tags() {
    let payload = r#"{"RuntimeValue":{"value":{"type":"Struct","value":{"type_":{"name":"Settled"},"fields":[["max",{"type":"U128","value":18446744073709551615}],["over",{"type":"U128","value":18446744073709551616}],["side",{"type":"Variant","tag":1,"fields":[],"type_":"0x0::m::Side"}]]}}}}"#;
    let trace = ndjson(&[
        open(1, "0x0", "m", "settle"),
        open_with(2, "0x2", "event", "emit", &format!("[{payload}]"), ""),
        close(2),
        close(1),
    ]);
    let events = tagged(&convert(&trace), "MoveEvent");
    assert_eq!(events.len(), 1, "{events:?}");
    let event: serde_json::Value = serde_json::from_str(&events[0]).unwrap();
    let fields = &event["fields"];
    // A u128 that fits in a u64 is a JSON number; a wider one is a string.
    assert!(fields["max"].is_number(), "{fields}");
    assert_eq!(fields["max"].to_string(), "18446744073709551615");
    assert_eq!(fields["over"], serde_json::json!("18446744073709551616"));
    assert_eq!(fields["side"]["tag"], serde_json::json!(1));
}

#[test]
fn aptos_function_ids_print_special_addresses_in_short_form() {
    let id = |address: &str| {
        let module = ModuleId {
            address: address.to_string(),
            name: "m".to_string(),
        };
        converter::aptos_function_id(&module, "f")
    };
    assert_eq!(id("0x0"), "0x0::m::f");
    assert_eq!(
        id("0x0000000000000000000000000000000000000000000000000000000000000000"),
        "0x0::m::f"
    );
    assert_eq!(id("0x1"), "0x1::m::f");
    assert_eq!(
        id("0x10"),
        "0x0000000000000000000000000000000000000000000000000000000000000010::m::f"
    );
}

// ---------------------------------------------------------------------------
// Effects
// ---------------------------------------------------------------------------

#[test]
fn reads_are_not_recorded_while_stepping_move_source_lines() {
    let source_map =
        SourceMapResolver::from_entries(vec![("m".to_string(), 0, "contract.move".to_string(), 3)]);
    let trace = ndjson(&[
        open(1, "0x0", "m", "f"),
        instr(0, "COPY_LOC"),
        r#"{"Effect":{"Read":{"location":{"Local":[1,1]},"root_value_read":{"RuntimeValue":{"value":{"type":"U64","value":5}}},"moved":false}}}"#.to_string(),
        close(1),
    ]);
    let read_names = |options| -> Vec<String> {
        values(&convert_with(&trace, &source_map, options))
            .into_iter()
            .map(|(n, _)| n)
            .filter(|n| n == "local_1")
            .collect()
    };
    assert!(
        read_names(ConverterOptions::default().with_debug_info_source_lines()).is_empty(),
        "a Read must not surface as a variable on a .move step"
    );
    // Control: without Move-source stepping the read is recorded.
    assert_eq!(read_names(ConverterOptions::default()), vec!["local_1"]);
}

#[test]
fn an_aborted_error_not_preceded_by_an_abort_instruction_keeps_the_bare_marker() {
    let trace = ndjson(&[
        open(1, "0x0", "m", "f"),
        instr(0, "ADD"),
        r#"{"Effect":{"Pop":{"RuntimeValue":{"value":{"type":"U64","value":7}}}}}"#.to_string(),
        r#"{"Effect":{"ExecutionError":"ABORTED"}}"#.to_string(),
        close(1),
    ]);
    assert_eq!(
        tagged(&convert(&trace), "MoveExecutionError"),
        vec!["ABORTED".to_string()]
    );
}

#[test]
fn ptb_commands_are_numbered_in_execution_order() {
    let trace = ndjson(&[
        external(
            r#"{"Summary":{"name":"PTBSummary","events":[{"MoveCall":{"pkg":"0x2","module":"m","function":"a"}},{"ExternalEvent":"SplitCoins"},{"MoveCall":{"pkg":"0x2","module":"m","function":"b"}}]}}"#,
        ),
        external(r#""MoveCallStart""#),
        open(1, "0x2", "m", "a"),
        close(1),
        external(r#""MoveCallEnd""#),
        external(r#"{"ExternalEvent":{"description":"split 5","name":"SplitCoins","values":[]}}"#),
        external(r#""MoveCallStart""#),
        open(3, "0x2", "m", "b"),
        close(3),
        external(r#""MoveCallEnd""#),
    ]);
    let events = convert(&trace);
    assert_eq!(
        tagged(&events, "MovePtbSummary"),
        vec!["0: 0x2::m::a\n1: SplitCoins\n2: 0x2::m::b".to_string()]
    );
    assert_eq!(
        tagged(&events, "MovePtbCommand"),
        vec![
            "start 0: MoveCall",
            "end 0: MoveCall",
            "1: SplitCoins (split 5)",
            "start 2: MoveCall",
            "end 2: MoveCall",
        ]
    );
    // PTB rows are structured trace events, not errors.
    assert!(events.iter().all(|e| match e {
        TraceLowLevelEvent::Event(r) if r.metadata.starts_with("MovePtb") =>
            r.kind == EventLogKind::TraceLogEvent,
        _ => true,
    }));
}

// ---------------------------------------------------------------------------
// Integer boundaries
// ---------------------------------------------------------------------------

#[test]
fn unsigned_integers_up_to_i64_max_are_ints_and_wider_ones_big_ints() {
    for ty in ["U64", "U128"] {
        match push_one(&format!(r#"{{"type":"{ty}","value":9223372036854775807}}"#)) {
            ValueRecord::Int { i, .. } => assert_eq!(i, i64::MAX, "{ty}"),
            other => panic!("{ty} i64::MAX should be an Int, got {other:?}"),
        }
        match push_one(&format!(r#"{{"type":"{ty}","value":9223372036854775808}}"#)) {
            ValueRecord::BigInt { b, negative, .. } => {
                assert_eq!(b, vec![0x80, 0, 0, 0, 0, 0, 0, 0], "{ty}");
                assert!(!negative);
            }
            other => panic!("{ty} i64::MAX + 1 should be a BigInt, got {other:?}"),
        }
    }
}

#[test]
fn a_big_int_magnitude_is_minimal_big_endian_even_with_a_leading_one_byte() {
    // 2^64 and 2^64 + 1: the leading byte is 0x01.
    for (text, bytes) in [
        ("18446744073709551616", vec![1, 0, 0, 0, 0, 0, 0, 0, 0]),
        ("18446744073709551617", vec![1, 0, 0, 0, 0, 0, 0, 0, 1]),
    ] {
        match push_one(&format!(r#"{{"type":"U128","value":{text}}}"#)) {
            ValueRecord::BigInt { b, .. } => assert_eq!(b, bytes, "{text}"),
            other => panic!("{text} should be a BigInt, got {other:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// References
// ---------------------------------------------------------------------------

/// The `(address, mutable, type_id)` of each reference a frame returns.
fn returned_references(return_values: &[&str]) -> Vec<(i64, bool, usize)> {
    let trace = ndjson(&[
        open(1, "0x0", "m", "f"),
        close_with(1, &format!("[{}]", return_values.join(","))),
    ]);
    let rets = returns(&convert(&trace));
    let ValueRecord::Tuple { elements, .. } = &rets[0] else {
        panic!("expected a tuple return, got {:?}", rets[0]);
    };
    elements
        .iter()
        .map(|e| match e {
            ValueRecord::Reference {
                address,
                mutable,
                type_id,
                ..
            } => (*address as i64, *mutable, type_id.0),
            other => panic!("expected a reference, got {other:?}"),
        })
        .collect()
}

fn imm_ref(location: &str) -> String {
    format!(r#"{{"ImmRef":{{"location":{location},"snapshot":{{"type":"U64","value":1}}}}}}"#)
}

fn mut_ref(location: &str) -> String {
    format!(r#"{{"MutRef":{{"location":{location},"snapshot":{{"type":"U64","value":1}}}}}}"#)
}

#[test]
fn immutable_and_mutable_references_have_distinct_types() {
    let refs = returned_references(&[
        &imm_ref(r#"{"Local":[1,0]}"#),
        &mut_ref(r#"{"Local":[1,0]}"#),
    ]);
    let (imm, mutable) = (refs[0], refs[1]);
    assert!(!imm.1 && mutable.1, "{refs:?}");
    assert_ne!(imm.2, mutable.2, "&T and &mut T share a type: {refs:?}");
    // Two borrows of one local share its address.
    assert_eq!(imm.0, mutable.0);
}

#[test]
fn borrows_of_distinct_storage_cells_have_distinct_addresses() {
    let cells = [
        r#"{"Local":[1,0]}"#,
        r#"{"Local":[0,256]}"#,
        r#"{"Local":[2,0]}"#,
        r#"{"Local":[0,512]}"#,
        r#"{"Indexed":[{"Local":[1,0]},1]}"#,
        r#"{"Indexed":[{"Local":[1,0]},2]}"#,
        r#"{"Global":5}"#,
        r#"{"Local":[0,5]}"#,
    ];
    let refs: Vec<String> = cells.iter().map(|c| imm_ref(c)).collect();
    let refs: Vec<&str> = refs.iter().map(String::as_str).collect();
    let addresses: Vec<i64> = returned_references(&refs)
        .into_iter()
        .map(|r| r.0)
        .collect();
    let distinct: std::collections::BTreeSet<i64> = addresses.iter().copied().collect();
    assert_eq!(
        distinct.len(),
        cells.len(),
        "addresses {addresses:?} for {cells:?}"
    );
    // Readers decode the address as a signed 64-bit integer.
    assert!(addresses.iter().all(|a| *a >= 0), "{addresses:?}");
}

// ---------------------------------------------------------------------------
// Type names in a written bundle
// ---------------------------------------------------------------------------

/// Convert `trace` into a bundle and return `ct-print --full` of it.
fn bundle_doc(test_name: &str, trace: &str, source_path: &Path) -> serde_json::Value {
    let ct_print = common::prerequisites::require_ct_print(test_name);
    let _nim = NIM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = tempfile::TempDir::new().unwrap();
    let out = tmp.path().join("ct-out");
    converter::convert_trace(
        trace.as_bytes(),
        &SourceMapResolver::empty(),
        source_path,
        &out,
    )
    .expect("convert_trace succeeds");
    let ct: PathBuf = std::fs::read_dir(&out)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|x| x == "ct"))
        .expect("a .ct container");
    let output = Command::new(&ct_print)
        .args(["--full", "--strip-paths"])
        .arg(&ct)
        .output()
        .expect("run ct-print");
    assert!(
        output.status.success(),
        "ct-print failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("ct-print emits JSON")
}

/// `varname -> type_name` of every variable value in the bundle.
fn var_types(doc: &serde_json::Value) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for ev in doc["events"].as_array().unwrap() {
        for v in ev["vars"].as_array().into_iter().flatten() {
            out.insert(
                v["varname"].as_str().unwrap().to_string(),
                v["type_name"].as_str().unwrap_or("").to_string(),
            );
        }
    }
    out
}

#[test]
fn a_nested_generic_struct_is_typed_by_its_full_instantiation() {
    let value = r#"{"type":"Struct","value":{"type_":{"name":"Box","type_args":[{"struct":{"name":"Coin","type_args":["USD"]}},"u8"]},"fields":[["inner",{"type":"U64","value":1}]]}}"#;
    let trace = ndjson(&[
        open(1, "0x0", "m", "f"),
        instr(0, "PACK"),
        format!(
            r#"{{"Effect":{{"Write":{{"location":{{"Local":[1,0]}},"root_value_after_write":{{"RuntimeValue":{{"value":{value}}}}}}}}}}}"#
        ),
        close(1),
    ]);
    let doc = bundle_doc(
        "a_nested_generic_struct_is_typed_by_its_full_instantiation",
        &trace,
        Path::new("contract.move"),
    );
    assert_eq!(
        var_types(&doc).get("local_0").map(String::as_str),
        Some("Box<Coin<USD>,u8>"),
        "{doc}"
    );
}

#[test]
fn a_multi_value_return_is_typed_as_a_tuple() {
    let trace = ndjson(&[
        open(1, "0x0", "m", "f"),
        open(2, "0x0", "m", "pair"),
        close_with(
            2,
            r#"[{"RuntimeValue":{"value":{"type":"U64","value":1}}},{"RuntimeValue":{"value":{"type":"U64","value":2}}}]"#,
        ),
        close(1),
    ]);
    let doc = bundle_doc(
        "a_multi_value_return_is_typed_as_a_tuple",
        &trace,
        Path::new("contract.move"),
    );
    let exit = doc["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "call_exit" && e["function"] == "pair")
        .unwrap_or_else(|| panic!("no call_exit for pair: {doc}"));
    let type_id = exit["return_value"]["type_id"].as_u64().unwrap() as usize;
    assert_eq!(exit["return_value"]["kind"], "Tuple", "{exit}");
    assert_eq!(doc["types"][type_id], "tuple", "{doc}");
}

#[test]
fn a_move_path_that_is_not_a_file_names_the_program_by_its_stem() {
    let trace = ndjson(&[open(1, "0x0", "m", "f"), close(1)]);
    let tmp = tempfile::TempDir::new().unwrap();
    let missing = tmp.path().join("not_here").join("demo_missing.move");
    let doc = bundle_doc(
        "a_move_path_that_is_not_a_file_names_the_program_by_its_stem",
        &trace,
        &missing,
    );
    assert_eq!(
        doc["metadata"]["program"], "demo_missing",
        "{}",
        doc["metadata"]
    );
}
