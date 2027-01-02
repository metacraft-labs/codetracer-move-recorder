//! Converting an Aptos replay: the value trace `aptos move replay --trace`
//! writes, with the disassembly of every module it entered.
//!
//! The fixture `tests/fixtures/aptos-7881330395/` is a real Aptos mainnet
//! transaction — version 7,881,330,395, an APT transfer through
//! `0x1::aptos_account::transfer` — replayed with the CodeTracer build of
//! the Aptos CLI (metacraft-labs/aptos-core, branch
//! `codetracer/value-tracing-aptos-node-v1.49.8`):
//!
//! * `trace.json.zst`: the trace (`--trace`), zstd-compressed;
//! * `0x…01/bytecode/<module>.mv.masm`: `aptos move disassemble` of each of
//!   the 16 framework modules the trace enters, as their bytecode was at
//!   version 7,881,330,394, the state the transaction ran on;
//! * `control-move-vm-trace.csv.zst`: what the STOCK Aptos CLI records for
//!   the same transaction (`MOVE_VM_TRACE`, one `function,pc` per line).
//!
//! Nothing is mocked: the files are what the tools wrote, read by the real
//! loader and converter.  Each assertion names a control that fails under
//! the defect it guards against (see `Verification-Harness-Traps.md`).

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use codetracer_trace_types::{EventLogKind, TraceLowLevelEvent, ValueRecord};
use codetracer_trace_writer_nim::NimTraceReaderHandle;
use codetracer_trace_writer_nim::non_streaming_trace_writer::NonStreamingTraceWriter;

use codetracer_move_recorder::aptos_adapter::{
    AptosEnrichedEntry, convert_aptos_trace, parse_move_vm_trace_csv,
};
use codetracer_move_recorder::aptos_replay::{self, convert_aptos_replay_dir};
use codetracer_move_recorder::converter::{self, ConverterOptions, MoveChain};
use codetracer_move_recorder::move_debug_info::{DebugInfo, parse_aptos_disassembly};

/// The Nim runtime behind the bundle writer and reader is process-global;
/// tests that touch it run one at a time.
static NIM_TEST_LOCK: Mutex<()> = Mutex::new(());

const FRAMEWORK: &str = "0x0000000000000000000000000000000000000000000000000000000000000001";

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/aptos-7881330395")
}

fn unzstd(path: &Path) -> Vec<u8> {
    zstd::decode_all(fs::File::open(path).unwrap()).unwrap()
}

fn trace() -> Vec<u8> {
    unzstd(&fixture().join("trace.json.zst"))
}

fn masm_path(module: &str) -> PathBuf {
    Path::new(FRAMEWORK)
        .join("bytecode")
        .join(format!("{module}.mv.masm"))
}

fn masm(module: &str) -> String {
    fs::read_to_string(fixture().join(masm_path(module))).unwrap()
}

fn debug_info() -> DebugInfo {
    let (info, rejected) = DebugInfo::from_aptos_replay_dir(&fixture()).unwrap();
    assert!(rejected.is_empty(), "{rejected:?}");
    info
}

/// The one `.ct` container a conversion wrote to `out`.
fn container(out: &Path) -> PathBuf {
    let cts: Vec<PathBuf> = fs::read_dir(out)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "ct"))
        .collect();
    assert_eq!(cts.len(), 1, "{cts:?}");
    cts.into_iter().next().unwrap()
}

/// What a real bundle records: (path, line) per step and the number of
/// values attached to each step.
struct Bundle {
    steps: Vec<(PathBuf, u64)>,
    values_per_step: Vec<u64>,
    reader: NimTraceReaderHandle,
}

/// Read a bundle back.  Callers hold `NIM_TEST_LOCK`.
fn read_bundle(ct: &Path) -> Bundle {
    let reader = NimTraceReaderHandle::open(ct.to_str().unwrap()).expect("bundle opens");
    let paths: Vec<PathBuf> = (0..reader.path_count())
        .map(|id| PathBuf::from(reader.path(id).unwrap()))
        .collect();
    let n = reader.step_count();
    let (mut path_ids, mut lines, mut columns) = (
        vec![0; n as usize],
        vec![0; n as usize],
        vec![0; n as usize],
    );
    let read = if reader.has_column_aware_steps() {
        reader
            .step_locations_with_columns(0, n, &mut path_ids, &mut lines, &mut columns)
            .unwrap()
    } else {
        reader
            .step_locations(0, n, &mut path_ids, &mut lines)
            .unwrap()
    };
    assert_eq!(read, n);
    let steps = path_ids
        .iter()
        .zip(&lines)
        .map(|(&p, &l)| (paths[p as usize].clone(), l))
        .collect();
    let values_per_step = (0..n).map(|s| reader.step_value_count(s)).collect();
    Bundle {
        steps,
        values_per_step,
        reader,
    }
}

/// The 1-based line of the first instruction of function definition
/// `index` in a `.masm` text, found by reading the text rather than through
/// the loader under test: the first line after the function's header that
/// is neither a `local` declaration nor a comment.
fn first_instruction_line(masm: &str, index: u64) -> u64 {
    let marker = format!("// Function definition at index {index}");
    let lines: Vec<&str> = masm.lines().collect();
    let at = lines.iter().position(|l| l.trim() == marker).unwrap();
    let body = at + 2; // the header is the line after the marker
    let offset = lines[body..]
        .iter()
        .position(|l| {
            let t = l.trim();
            !t.starts_with("local ") && !t.starts_with("//")
        })
        .unwrap();
    (body + offset + 1) as u64
}

fn instruction_count(trace: &[u8]) -> usize {
    String::from_utf8_lossy(trace)
        .lines()
        .filter(|l| l.starts_with("{\"Instruction\""))
        .count()
}

/// Convert the fixture in memory and return the writer's events.
fn in_memory(
    trace: &[u8],
    debug_info: DebugInfo,
    options: ConverterOptions,
) -> Vec<TraceLowLevelEvent> {
    let mut writer = NonStreamingTraceWriter::new("aptos", &[]);
    converter::convert_trace_into_writer_with_debug_info(
        trace,
        Path::new("transaction.masm"),
        debug_info,
        &mut writer,
        options,
    )
    .expect("conversion succeeds");
    writer.events
}

fn events_tagged<'a>(events: &'a [TraceLowLevelEvent], tag: &str) -> Vec<&'a str> {
    events
        .iter()
        .filter_map(|e| match e {
            TraceLowLevelEvent::Event(r) if r.metadata == tag => Some(r.content.as_str()),
            _ => None,
        })
        .collect()
}

fn function_names(events: &[TraceLowLevelEvent]) -> BTreeSet<String> {
    events
        .iter()
        .filter_map(|e| match e {
            TraceLowLevelEvent::Function(f) => Some(f.name.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn every_entered_module_disassembly_loads() {
    let info = debug_info();
    let modules = aptos_replay::executed_modules(&trace()).unwrap();
    assert_eq!(modules.len(), 16, "{modules:?}");
    assert_eq!(info.module_count(), modules.len());
    for (address, module) in &modules {
        assert!(
            info.module(address, module).is_some(),
            "no disassembly loaded for {address}::{module}"
        );
    }
}

/// A trace of two lines that opens one frame.
fn trace_with_module(address: &str, name: &str) -> Vec<u8> {
    let module = serde_json::json!({ "address": address, "name": name });
    let frame = serde_json::json!({ "frame": { "module": module } });
    format!("{{}}\n{{\"OpenFrame\":{frame}}}\n").into_bytes()
}

#[test]
fn control_every_name_the_vm_gives_a_module_or_a_script_is_taken() {
    for name in ["coin", "C9_", "_x", "a$b", "$x", "<SELF>", "<SELF>_12"] {
        for address in ["1", "0x1", "0xAb", &"f".repeat(64)] {
            let modules =
                aptos_replay::executed_modules(&trace_with_module(address, name)).unwrap();
            let (found, taken) = modules.into_iter().next().unwrap();
            assert_eq!((found.len(), taken.as_str()), (64, name));
        }
    }
}

#[test]
fn a_name_or_an_address_that_is_none_is_refused() {
    let refusal = |address: &str, name: &str| {
        let error = aptos_replay::executed_modules(&trace_with_module(address, name))
            .expect_err(&format!("{address:?} {name:?} is taken"));
        format!("{error:#}")
    };
    for name in [
        "",
        "_",
        "$",
        "9a",
        "..",
        "../a",
        "a/b",
        "/a",
        "a:b",
        "a\\b",
        "a.b",
        "a b",
        "a?b",
        "\u{e9}",
        "<SELF>_",
        "<SELF>_1x",
        "<SELF>1",
        "<SELF>/a",
        "<self>",
    ] {
        let error = refusal("0x1", name);
        assert!(error.ends_with("is no Move module name"), "{error}");
        assert!(error.starts_with("trace line 2: "), "{error}");
    }
    assert!(refusal("0x1", "a\nb").contains("a\\nb is no"));
    for address in [
        "",
        "0x",
        "0x../1",
        "..",
        "1/2",
        "0x1g",
        "0x0x1",
        &"0".repeat(65),
    ] {
        let error = refusal(address, "coin");
        assert!(error.ends_with("is no Move address"), "{error}");
    }
}

#[test]
fn each_instruction_steps_on_its_disassembly_line() {
    let _nim = NIM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let out = tempfile::tempdir().unwrap();
    let conversion = convert_aptos_replay_dir(&fixture(), out.path()).unwrap();
    assert_eq!(
        (conversion.modules_loaded, conversion.modules_rejected.len()),
        (16, 0)
    );
    let bundle = read_bundle(&container(out.path()));
    let trace = trace();
    let instructions = instruction_count(&trace);

    // Every instruction is its own line of its disassembly, so every
    // instruction is a step: none is dropped and none is invented.  The
    // one more is the trace's start step, `<toplevel>`'s, at the entry
    // function's first instruction.
    assert_eq!(
        bundle.steps.len(),
        instructions + 1,
        "one step per instruction"
    );
    assert_eq!(
        bundle.steps[0], bundle.steps[1],
        "the start step is at the first instruction"
    );

    // Every step is on a framework disassembly, recorded relative to the
    // replay directory, at a line that exists in it.
    let texts: HashMap<PathBuf, usize> = aptos_replay::executed_modules(&trace)
        .unwrap()
        .into_iter()
        .map(|(_, m)| (masm_path(&m), masm(&m).lines().count()))
        .collect();
    for (path, line) in &bundle.steps {
        let len = texts
            .get(path)
            .unwrap_or_else(|| panic!("step on unexpected path {path:?}"));
        assert!((1..=*len as u64).contains(line), "{path:?}:{line}");
    }

    // The payload, `0x1::aptos_account::transfer` (definition 1), starts on
    // its first instruction line.
    let transfer = (
        masm_path("aptos_account"),
        first_instruction_line(&masm("aptos_account"), 1),
    );
    assert!(bundle.steps.contains(&transfer), "{transfer:?}");
    // The entry step is the prologue's first instruction.
    assert_eq!(
        bundle.steps[0],
        (
            masm_path("transaction_validation"),
            first_instruction_line(&masm("transaction_validation"), 24)
        )
    );
}

#[test]
fn control_without_disassembly_the_steps_are_on_the_trace_listing() {
    // The same trace with no disassembly steps through the listing of the
    // instructions its trace names, never through transaction.masm, so the
    // steps above stand on the disassembly by its own doing.
    let _nim = NIM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let out = tempfile::tempdir().unwrap();
    converter::convert_trace_with_debug_info(
        &trace(),
        Path::new("transaction.masm"),
        DebugInfo::empty(),
        out.path(),
        ConverterOptions::default(),
        None,
    )
    .unwrap();
    let bundle = read_bundle(&container(out.path()));
    assert!(bundle.steps.len() > 1);
    let on_masm: Vec<_> = bundle
        .steps
        .iter()
        .filter(|(p, _)| p.extension().is_none_or(|e| e != "listing"))
        .collect();
    assert!(on_masm.is_empty(), "{on_masm:?}");
    // The listings are carried with the recording.
    let listed = bundle.steps[0].0.clone();
    assert!(
        out.path().join("files").join(&listed).is_file(),
        "{listed:?}"
    );
}

#[test]
fn typed_values_are_recorded_at_the_steps_that_produce_them() {
    let _nim = NIM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let out = tempfile::tempdir().unwrap();
    convert_aptos_replay_dir(&fixture(), out.path()).unwrap();
    let bundle = read_bundle(&container(out.path()));

    // Values spread over the steps instead of piling up on the entry step.
    // Most instructions move a value (a load, a local access, a call's
    // arguments); the rest (branches, `ret`, `nop`, ...) leave none.
    let steps_with_values = bundle.values_per_step.iter().filter(|&&n| n > 0).count();
    assert!(
        steps_with_values * 10 > bundle.steps.len() * 8,
        "only {steps_with_values} of {} steps carry values",
        bundle.steps.len()
    );
    assert!(bundle.values_per_step[0] < 10);

    // The payload's entry step holds typed values for its parameters and
    // the locals its first instruction touches.
    let transfer_line = first_instruction_line(&masm("aptos_account"), 1);
    let step = bundle
        .steps
        .iter()
        .position(|s| *s == (masm_path("aptos_account"), transfer_line))
        .unwrap() as u64;
    let values: Vec<serde_json::Value> =
        serde_json::from_str(&bundle.reader.values_json(step).unwrap()).unwrap();
    let named: Vec<(String, String)> = values
        .iter()
        .map(|v| {
            (
                bundle
                    .reader
                    .varname(v["varname_id"].as_u64().unwrap())
                    .unwrap(),
                bundle
                    .reader
                    .type_name(v["type_id"].as_u64().unwrap())
                    .unwrap(),
            )
        })
        .collect();
    // `transfer(l0: &signer, l1: address, l2: u64)`: its typed arguments,
    // and the first instruction's read of `l1` and push of the address.
    for expected in [
        ("arg0", "&"),
        ("arg1", "address"),
        ("arg2", "u64"),
        ("local_1", "address"),
        ("stack_top", "address"),
    ] {
        assert!(
            named.contains(&(expected.0.to_string(), expected.1.to_string())),
            "{expected:?} not among the payload entry step's values {named:?}"
        );
    }
}

#[test]
fn control_the_stock_move_vm_trace_carries_no_values() {
    // The stock Aptos CLI's MOVE_VM_TRACE for the same transaction, through
    // the CSV adapter: it has steps (one per pc) but no value at any of
    // them, which is what the value trace adds.
    let _nim = NIM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let csv = String::from_utf8(unzstd(&fixture().join("control-move-vm-trace.csv.zst"))).unwrap();
    let entries: Vec<AptosEnrichedEntry> = parse_move_vm_trace_csv(&csv)
        .into_iter()
        .map(|trace| AptosEnrichedEntry {
            trace,
            gas_cost: None,
            total_gas: None,
        })
        .collect();
    // The stock CLI saw the same execution: one entry per instruction.
    assert_eq!(entries.len(), instruction_count(&trace()));
    let out = tempfile::tempdir().unwrap();
    convert_aptos_trace(&entries, Path::new("aptos_transaction.move"), out.path()).unwrap();
    let bundle = read_bundle(&container(out.path()));
    assert!(bundle.steps.len() > 1000);
    assert_eq!(bundle.values_per_step.iter().sum::<u64>(), 0);
}

#[test]
fn events_are_detected_once_each_through_the_aptos_event_store() {
    let events = in_memory(&trace(), debug_info(), ConverterOptions::default());
    let emitted = events_tagged(&events, "MoveEvent");
    // The transfer withdraws, deposits, and the epilogue reports the fee:
    // three events, each reported once although it passes through both
    // `0x1::event::emit` and the `write_module_event_to_store` native.
    assert_eq!(emitted.len(), 3, "{emitted:?}");
    for (event, name) in emitted.iter().zip(["Withdraw", "Deposit", "FeeStatement"]) {
        assert!(
            event.contains(&format!("\"struct\":\"{name}\"")),
            "{event} should be a {name}"
        );
    }
    // CONTROL: read as a Sui trace, where events are `0x2::event::emit`,
    // the same trace reports none.
    let as_sui = in_memory(
        &trace(),
        debug_info(),
        ConverterOptions::default().with_chain(MoveChain::Sui),
    );
    assert!(events_tagged(&as_sui, "MoveEvent").is_empty());
}

#[test]
fn the_payload_frame_is_named_and_announced_as_the_payload() {
    let events = in_memory(&trace(), debug_info(), ConverterOptions::default());
    assert_eq!(
        events_tagged(&events, "MoveTransactionPhase"),
        vec![
            "prologue: 0x1::transaction_validation::versioned_prologue",
            "payload: 0x1::aptos_account::transfer",
            "epilogue: 0x1::transaction_validation::versioned_epilogue",
        ]
    );
    let names = function_names(&events);
    assert!(names.contains("0x1::aptos_account::transfer"), "{names:?}");
    // Functions that share a short name stay apart.
    assert!(names.contains("0x1::account::exists_at"), "{names:?}");
    assert!(names.contains("0x1::object::exists_at"), "{names:?}");
    // CONTROL: read as Sui, the outer module is the prologue's and every
    // framework frame keeps its bare name, so the payload is just
    // `transfer` and no phase is announced.
    let as_sui = in_memory(
        &trace(),
        debug_info(),
        ConverterOptions::default().with_chain(MoveChain::Sui),
    );
    let sui_names = function_names(&as_sui);
    assert!(sui_names.contains("transfer"));
    assert!(!sui_names.contains("0x1::aptos_account::transfer"));
    assert!(events_tagged(&as_sui, "MoveTransactionPhase").is_empty());
}

#[test]
fn the_chain_is_detected_from_the_trace() {
    // No chain given: the prologue frame identifies Aptos.
    let detected = in_memory(&trace(), DebugInfo::empty(), ConverterOptions::default());
    assert_eq!(events_tagged(&detected, "MoveEvent").len(), 3);
}

/// Aptos-shaped NDJSON (it opens with the prologue, so the converter reads
/// it as Aptos) whose frame writes one value of every signed width.
fn signed_trace() -> String {
    let write = |slot: u64, value: &str| {
        format!(
            r#"{{"Effect":{{"Write":{{"location":{{"Local":[0,{slot}]}},"root_value_after_write":{{"RuntimeValue":{{"value":{value}}}}}}}}}}}"#
        )
    };
    [
        r#"{"version":3}"#.to_string(),
        r#"{"OpenFrame":{"frame":{"frame_id":0,"function_name":"versioned_prologue","module":{"address":"0000000000000000000000000000000000000000000000000000000000000001","name":"transaction_validation"},"version_id":"0000000000000000000000000000000000000000000000000000000000000001","binary_member_index":24,"type_instantiation":[],"return_types":[],"parameters":[],"locals_types":[],"is_native":false},"gas_left":1000}}"#.to_string(),
        r#"{"Instruction":{"type_parameters":[],"pc":0,"gas_left":1000,"instruction":"LD_I64"}}"#.to_string(),
        write(0, r#"{"type":"I8","value":-128}"#),
        write(1, r#"{"type":"I16","value":-300}"#),
        write(2, r#"{"type":"I32","value":-70000}"#),
        write(3, r#"{"type":"I64","value":-5}"#),
        write(4, r#"{"type":"I128","value":"-42"}"#),
        write(5, r#"{"type":"I128","value":"-170141183460469231731687303715884105728"}"#),
        write(
            6,
            r#"{"type":"I256","value":"-57896044618658097711785492504343953926634992332820282019728792003956564819968"}"#,
        ),
        r#"{"CloseFrame":{"frame_id":0,"return_":[],"gas_left":900}}"#.to_string(),
    ]
    .join("\n")
}

/// Each variable's recorded type name, as a real bundle names it.
fn bundle_value_types(trace: &str) -> HashMap<String, String> {
    let _nim = NIM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let out = tempfile::tempdir().unwrap();
    converter::convert_trace_with_debug_info(
        trace.as_bytes(),
        Path::new("transaction.masm"),
        DebugInfo::empty(),
        out.path(),
        ConverterOptions::default(),
        None,
    )
    .unwrap();
    let bundle = read_bundle(&container(out.path()));
    #[derive(serde::Deserialize)]
    struct StepValue {
        varname_id: u64,
        type_id: u64,
    }
    let mut types = HashMap::new();
    for step in 0..bundle.steps.len() as u64 {
        let values: Vec<StepValue> =
            serde_json::from_str(&bundle.reader.values_json(step).unwrap()).unwrap();
        for v in values {
            types.insert(
                bundle.reader.varname(v.varname_id).unwrap(),
                bundle.reader.type_name(v.type_id).unwrap(),
            );
        }
    }
    types
}

#[test]
fn signed_integers_round_trip_with_their_types() {
    let events = in_memory(
        signed_trace().as_bytes(),
        DebugInfo::empty(),
        ConverterOptions::default(),
    );
    let types = bundle_value_types(&signed_trace());
    let mut names = Vec::new();
    let mut values: HashMap<String, (String, ValueRecord)> = HashMap::new();
    for event in &events {
        match event {
            TraceLowLevelEvent::VariableName(n) => names.push(n.clone()),
            TraceLowLevelEvent::Value(v) => {
                let name = names[v.variable_id.0].clone();
                values.insert(name.clone(), (types[&name].clone(), v.value.clone()));
            }
            _ => {}
        }
    }
    let int = |slot: &str| match &values[slot] {
        (ty, ValueRecord::Int { i, .. }) => (ty.as_str(), *i),
        other => panic!("{slot}: expected an Int, got {other:?}"),
    };
    assert_eq!(int("local_0"), ("i8", -128));
    assert_eq!(int("local_1"), ("i16", -300));
    assert_eq!(int("local_2"), ("i32", -70000));
    assert_eq!(int("local_3"), ("i64", -5));
    assert_eq!(int("local_4"), ("i128", -42));
    // An i128 wider than i64 keeps its sign and full magnitude (2^127).
    match &values["local_5"] {
        (ty, ValueRecord::BigInt { b, negative, .. }) => {
            assert_eq!(ty, "i128");
            assert!(*negative);
            let mut magnitude = vec![0x80];
            magnitude.extend([0; 15]);
            assert_eq!(b, &magnitude);
        }
        other => panic!("expected a BigInt, got {other:?}"),
    }
    match &values["local_6"] {
        (ty, ValueRecord::String { text, .. }) => {
            assert_eq!(ty, "i256");
            assert_eq!(
                text,
                "-57896044618658097711785492504343953926634992332820282019728792003956564819968"
            );
        }
        other => panic!("expected decimal text, got {other:?}"),
    }
    // CONTROL: every signed width was written, and none was read as
    // unsigned (an unsigned reading could not hold a negative value).
    assert_eq!(values.len(), 7);
}

#[test]
fn disassembly_parsing_counts_pcs_and_checks_the_markers() {
    let masm = "\
// Bytecode version v10
module 0x1::m
// Function definition at index 0
public fun f(l0: u64): u64
    local l1: u64
    copy_loc l0
    st_loc l1
    move_loc l1
    br_false l0
    ld_u64 1
    // @5
    ret
l0: ld_u64 2
    ret

// Function definition at index 1
native fun g(l0: u64)
";
    let parsed = parse_aptos_disassembly(masm).unwrap();
    assert_eq!(
        (parsed.address.as_str(), parsed.module.as_str()),
        ("0x1", "m")
    );
    let f = &parsed.functions[&0];
    assert_eq!(f.name, "f");
    assert_eq!(f.definition_line, 4);
    // pc 0 is the first instruction after the `local` line; pc 6 is the
    // labelled one, whose column is after its label.
    assert_eq!(f.pc_to_line(0), Some(6));
    assert_eq!(f.pc_to_line(5), Some(12));
    assert_eq!(f.pc_to_line(6), Some(13));
    assert_eq!(f.pc_to_column(6), Some(5));
    assert_eq!(f.pc_to_line(8), None);
    assert!(parsed.functions[&1].pc_to_line.is_empty());
    // CONTROL: a marker that disagrees with the count is refused.
    let skewed = masm.replace("// @5", "// @4");
    assert!(parse_aptos_disassembly(&skewed).unwrap_err().contains("@4"));
}

#[test]
fn a_disassembly_of_another_module_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let bytecode = dir.path().join(FRAMEWORK).join("bytecode");
    fs::create_dir_all(&bytecode).unwrap();
    // `signer`'s text filed as `event`.
    fs::write(bytecode.join("event.mv.masm"), masm("signer")).unwrap();
    let (info, rejected) = DebugInfo::from_aptos_replay_dir(dir.path()).unwrap();
    assert_eq!(info.module_count(), 0);
    assert_eq!(rejected.len(), 1, "{rejected:?}");
    // CONTROL: filed under its own name it loads.
    fs::rename(
        bytecode.join("event.mv.masm"),
        bytecode.join("signer.mv.masm"),
    )
    .unwrap();
    let (info, rejected) = DebugInfo::from_aptos_replay_dir(dir.path()).unwrap();
    assert_eq!((info.module_count(), rejected.len()), (1, 0));
}

#[test]
fn event_kind_is_a_structured_trace_event() {
    // The detected events use the same structured kind as Sui's.
    let events = in_memory(&trace(), debug_info(), ConverterOptions::default());
    let kinds: BTreeSet<String> = events
        .iter()
        .filter_map(|e| match e {
            TraceLowLevelEvent::Event(r) if r.metadata == "MoveEvent" => {
                Some(format!("{:?}", r.kind))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        kinds,
        BTreeSet::from([format!("{:?}", EventLogKind::TraceLogEvent)])
    );
}

// ── A module positioned on its published source ──────────────────────────
//
// A source provider that proved a module's published source against its
// bytes writes, beside them, `source/<module>.move` and a source map
// (`source/<module>.json`, `codetracer/aptos-source-map@1`).  These tests
// give `0x1::chain_id` such a map in a copy of the fixture.  The texts and
// the map are written here and are NOT the chain's: what is under test is
// that the recorder positions steps by a map only when the map is bound to
// the module bytes and texts beside it, and how it positions them.

/// `0x1::chain_id`, as the map below positions it.  `get` is definition 0.
const CHAIN_ID_MOVE: &str = "module 0x1::chain_id {\n    public fun get(): u8 acquires ChainId {\n        borrow_global<ChainId>(@aptos_framework).id\n    }\n}\n";
/// A second file, standing for a module whose code the compiler inlined.
const INLINED_MOVE: &str = "module 0x1::inlined {\n    // read through a reference\n    inline fun read(r: &u8): u8 { *r }\n}\n";
const CHAIN_ID_BYTES: &[u8] = b"the module bytes the map is bound to";

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn source_rel(module: &str) -> PathBuf {
    Path::new(FRAMEWORK)
        .join("source")
        .join(format!("{module}.move"))
}

/// A copy of the fixture whose `0x1::chain_id` has a published-source map.
/// `get`'s five instructions (`ld_const`, `borrow_global`, `borrow_field`,
/// `read_ref`, `ret`) are mapped: pcs 0–1 to line 3 of `chain_id.move`, pcs
/// 2–3 to line 3 of `inlined.move` (the SAME line number in another file),
/// pc 4 to line 4 of `chain_id.move`.  `edit` may break a binding.
fn fixture_with_source_map(edit: impl Fn(&Path, &mut serde_json::Value)) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    copy_dir(&fixture(), dir.path());
    let pkg = dir.path().join(FRAMEWORK);
    fs::write(pkg.join("bytecode/chain_id.mv"), CHAIN_ID_BYTES).unwrap();
    fs::create_dir_all(pkg.join("source")).unwrap();
    fs::write(dir.path().join(source_rel("chain_id")), CHAIN_ID_MOVE).unwrap();
    fs::write(dir.path().join(source_rel("inlined")), INLINED_MOVE).unwrap();
    let own = sha256_hex(CHAIN_ID_MOVE.as_bytes());
    let other = sha256_hex(INLINED_MOVE.as_bytes());
    let at = |hash: &str, text: &str, needle: &str| {
        let start = text.find(needle).unwrap();
        serde_json::json!({"file_hash": hash, "start": start, "end": start + needle.len()})
    };
    let line3 = at(
        &own,
        CHAIN_ID_MOVE,
        "borrow_global<ChainId>(@aptos_framework).id",
    );
    let inlined3 = at(&other, INLINED_MOVE, "*r");
    let line4 = at(&own, CHAIN_ID_MOVE, "    }\n}");
    let mut map = serde_json::json!({
        "format": "codetracer/aptos-source-map@1",
        "module_name": ["0x1", "chain_id"],
        "bytecode_sha256": sha256_hex(CHAIN_ID_BYTES),
        "definition_location": at(&own, CHAIN_ID_MOVE, "chain_id"),
        "source_files": {
            own.clone(): source_rel("chain_id").to_str().unwrap(),
            other.clone(): source_rel("inlined").to_str().unwrap(),
        },
        "function_map": {
            "0": {
                "definition_location": at(&own, CHAIN_ID_MOVE, "get"),
                "parameters": [],
                "locals": [],
                "code_map": {"0": line3, "1": line3, "2": inlined3, "3": inlined3, "4": line4},
            }
        }
    });
    edit(dir.path(), &mut map);
    fs::write(pkg.join("source/chain_id.json"), map.to_string()).unwrap();
    dir
}

/// The steps a conversion of `dir` recorded, and what it refused.
fn convert_dir(dir: &Path) -> (Bundle, Vec<String>) {
    let out = tempfile::tempdir().unwrap();
    let conversion = convert_aptos_replay_dir(dir, out.path()).unwrap();
    let rejected = conversion
        .modules_rejected
        .iter()
        .map(|r| format!("{r:?}"))
        .collect();
    (read_bundle(&container(out.path())), rejected)
}

#[test]
fn a_bound_source_map_positions_the_module_on_its_source() {
    let _nim = NIM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = fixture_with_source_map(|_, _| {});
    let (bundle, rejected) = convert_dir(dir.path());
    assert!(rejected.is_empty(), "{rejected:?}");
    let own = source_rel("chain_id");
    let other = source_rel("inlined");
    // No step of `chain_id` is on its disassembly any more…
    assert!(
        !bundle
            .steps
            .iter()
            .any(|(p, _)| *p == masm_path("chain_id")),
        "a step is still on the disassembly"
    );
    // …and `get` steps through its source: line 3, then the inlined code at
    // line 3 of ANOTHER file (a new step although the line number is the
    // same), then line 4.  Five instructions, three positions.
    let on_source: Vec<(PathBuf, u64)> = bundle
        .steps
        .iter()
        .filter(|(p, _)| *p == own || *p == other)
        .cloned()
        .collect();
    let get = vec![(own.clone(), 3), (other.clone(), 3), (own.clone(), 4)];
    assert!(!on_source.is_empty(), "no step on the source");
    assert_eq!(on_source.len() % 3, 0, "{on_source:?}");
    for call in on_source.chunks(3) {
        assert_eq!(call, get.as_slice());
    }
    // Every other module still steps on its disassembly.
    assert!(
        bundle
            .steps
            .iter()
            .any(|(p, _)| *p == masm_path("timestamp"))
    );
}

#[test]
fn control_a_map_of_other_bytes_is_refused_and_the_module_stays_on_its_disassembly() {
    let _nim = NIM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = fixture_with_source_map(|_, map| {
        map["bytecode_sha256"] = serde_json::json!(sha256_hex(b"some other module bytes"));
    });
    let (bundle, rejected) = convert_dir(dir.path());
    assert_eq!(rejected.len(), 1, "{rejected:?}");
    assert!(rejected[0].contains("SourceMap") && rejected[0].contains("is the map of bytecode"));
    assert!(
        !bundle
            .steps
            .iter()
            .any(|(p, _)| *p == source_rel("chain_id"))
    );
    // The same five instructions are five disassembly lines again.
    assert!(
        bundle
            .steps
            .iter()
            .any(|(p, _)| *p == masm_path("chain_id"))
    );
}

#[test]
fn control_a_text_the_map_was_not_made_for_is_refused() {
    let _nim = NIM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // The inlined file is edited after the map named its hash.
    let dir = fixture_with_source_map(|root, _| {
        fs::write(
            root.join(source_rel("inlined")),
            INLINED_MOVE.replace("*r", "0u8"),
        )
        .unwrap();
    });
    let (bundle, rejected) = convert_dir(dir.path());
    assert_eq!(rejected.len(), 1, "{rejected:?}");
    assert!(rejected[0].contains("inlined.move"), "{rejected:?}");
    assert!(
        !bundle
            .steps
            .iter()
            .any(|(p, _)| *p == source_rel("chain_id"))
    );
    assert!(
        bundle
            .steps
            .iter()
            .any(|(p, _)| *p == masm_path("chain_id"))
    );
}

/// The texts that a recording of `dir` carries, by their names.
fn carried(dir: &Path) -> HashMap<PathBuf, String> {
    let out = tempfile::tempdir().unwrap();
    convert_aptos_replay_dir(dir, out.path()).unwrap();
    let files = out.path().join("files");
    walkdir::WalkDir::new(&files)
        .into_iter()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| {
            let name = entry.path().strip_prefix(&files).unwrap();
            let text = fs::read_to_string(entry.path()).unwrap();
            (name.to_path_buf(), text)
        })
        .collect()
}

#[test]
fn a_kept_folder_recorded_again_keeps_its_texts() {
    let _nim = NIM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = fixture_with_source_map(|_, _| {});
    let first = carried(dir.path());
    assert_eq!(first[&source_rel("chain_id")], CHAIN_ID_MOVE);
    assert_eq!(first[&source_rel("inlined")], INLINED_MOVE);
    assert!(first.contains_key(&masm_path("timestamp")));
    assert_eq!(carried(dir.path()), first);
}

/// A call that runs no instruction has no step, but its module's listing is
/// listed, and the recording carries its text.
#[test]
fn a_listing_without_a_step_is_carried() {
    let _nim = NIM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = fixture_with_source_map(|_, _| {});
    let trace = String::from_utf8(trace()).unwrap();
    let mut lines: Vec<&str> = trace.lines().collect();
    let call = format!(
        r#"{{"OpenFrame":{{"frame":{{"frame_id":999999,"function_name":"idle","module":{{"address":"{0}","name":"no_steps"}},"version_id":"{0}","binary_member_index":0,"type_instantiation":[],"return_types":[],"parameters":[],"locals_types":[],"is_native":false}},"gas_left":1}}}}"#,
        &FRAMEWORK[2..]
    );
    let close = r#"{"CloseFrame":{"frame_id":999999,"return_":[],"gas_left":1}}"#;
    let first = lines.iter().position(|l| l.contains("\"Instruction\""));
    let after = first.unwrap() + 1;
    lines.splice(after..after, [call.as_str(), close]);
    let encoded = zstd::encode_all(lines.join("\n").as_bytes(), 1).unwrap();
    fs::write(dir.path().join("trace.json.zst"), encoded).unwrap();

    let (bundle, _) = convert_dir(dir.path());
    let is_it = |path: &Path| path.ends_with("no_steps.listing");
    assert!(!bundle.steps.iter().any(|(path, _)| is_it(path)));
    let texts = carried(dir.path());
    let listing = texts.iter().find(|(path, _)| is_it(path));
    let (_, text) = listing.expect("the listing's text");
    assert!(text.contains("idle"), "{text}");
}

/// A source or a disassembly is an ordinary file in the replay's folder.
#[cfg(unix)]
#[test]
fn a_text_that_is_not_in_the_folder_is_not_carried() {
    use std::os::unix::fs::symlink;
    let _nim = NIM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let outside = tempfile::tempdir().unwrap();
    let inlined = outside.path().join("inlined.move");
    fs::write(&inlined, INLINED_MOVE).unwrap();
    let hash = sha256_hex(INLINED_MOVE.as_bytes());
    let linked = fixture_with_source_map(|root, _| {
        fs::remove_file(root.join(source_rel("inlined"))).unwrap();
        symlink(&inlined, root.join(source_rel("inlined"))).unwrap();
    });
    let linked_folder = fixture_with_source_map(|root, map| {
        symlink(outside.path(), root.join("beside")).unwrap();
        map["source_files"][&hash] = serde_json::json!("beside/inlined.move");
    });
    let led_out = fixture_with_source_map(|root, map| {
        let up = "../".repeat(root.components().count());
        let path = format!("{up}{}", inlined.strip_prefix("/").unwrap().display());
        map["source_files"][&hash] = serde_json::json!(path);
    });
    let linked_map = fixture_with_source_map(|_, _| {});
    let map = Path::new(&source_rel("chain_id")).with_extension("json");
    fs::rename(linked_map.path().join(&map), outside.path().join("m.json")).unwrap();
    symlink(outside.path().join("m.json"), linked_map.path().join(&map)).unwrap();
    for dir in [&linked, &linked_folder, &led_out, &linked_map] {
        let texts = carried(dir.path());
        assert!(!texts.values().any(|text| text == INLINED_MOVE));
        // The module is on its disassembly again.
        assert!(!texts.contains_key(&source_rel("chain_id")));
        assert!(texts.contains_key(&masm_path("chain_id")));
    }

    let masm = linked.path().join(masm_path("timestamp"));
    let moved = outside.path().join("timestamp.mv.masm");
    fs::copy(&masm, &moved).unwrap();
    fs::remove_file(&masm).unwrap();
    symlink(&moved, &masm).unwrap();
    assert!(!carried(linked.path()).contains_key(&masm_path("timestamp")));
}

// ---- kept `--replay-dir` belongs to one network and version ----
//
// MOCK JUSTIFICATION: `aptos` and `curl` are replaced by small shell scripts.
// The real CLI replays a transaction fetched from a live REST node, which a
// test cannot depend on. The scripts reproduce only the part of the CLI
// contract the recorder relies on — `move replay --trace` writes a trace,
// `move disassemble` writes the fixture's `.mv.masm`, and `curl` answers with
// a bytecode header — and the traces they write are either the committed
// fixture or a short Aptos-shaped trace naming `chain_id::get`. Everything
// the recorder does with that output runs unmocked.

#[cfg(unix)]
mod replay_dir_cli {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Output};

    const RECORDING_ID: &str = "019a4b9e-8d00-7abc-8def-0123456789ab";
    const FIXTURE_VERSION: &str = "7881330395";

    fn write_script(dir: &Path, name: &str, body: &str) {
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\nset -e\n{body}")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    struct Sandbox {
        root: tempfile::TempDir,
        bin: PathBuf,
        kept: PathBuf,
    }

    impl Sandbox {
        fn new() -> Self {
            let root = tempfile::TempDir::new().unwrap();
            let bin = root.path().join("bin");
            let kept = root.path().join("kept");
            fs::create_dir_all(&bin).unwrap();
            fs::create_dir_all(&kept).unwrap();
            Sandbox { root, bin, kept }
        }

        fn out(&self, name: &str) -> PathBuf {
            let out = self.root.path().join(name);
            fs::create_dir_all(&out).unwrap();
            out
        }

        fn run(&self, args: &[&str]) -> Output {
            let path = format!(
                "{}:{}",
                self.bin.display(),
                std::env::var("PATH").unwrap_or_default()
            );
            Command::new(env!("CARGO_BIN_EXE_codetracer-move-recorder"))
                .args(args)
                .env("PATH", path)
                .env_remove("CODETRACER_MOVE_RECORDER_DISABLED")
                .output()
                .expect("failed to run codetracer-move-recorder")
        }
    }

    fn version_one_trace() -> &'static str {
        concat!(
            "{\"version\":3}\n",
            "{\"OpenFrame\":{\"frame\":{\"frame_id\":0,\"function_name\":\"versioned_prologue\",\"module\":{\"address\":\"0000000000000000000000000000000000000000000000000000000000000001\",\"name\":\"transaction_validation\"},\"version_id\":\"0000000000000000000000000000000000000000000000000000000000000001\",\"binary_member_index\":24,\"type_instantiation\":[],\"return_types\":[],\"parameters\":[],\"locals_types\":[],\"is_native\":false},\"gas_left\":1000}}\n",
            "{\"Instruction\":{\"type_parameters\":[],\"pc\":0,\"gas_left\":1000,\"instruction\":\"LD_U64\"}}\n",
            "{\"CloseFrame\":{\"frame_id\":0,\"return_\":[],\"gas_left\":900}}\n",
            "{\"OpenFrame\":{\"frame\":{\"frame_id\":1,\"function_name\":\"get\",\"module\":{\"address\":\"0000000000000000000000000000000000000000000000000000000000000001\",\"name\":\"chain_id\"},\"version_id\":\"0000000000000000000000000000000000000000000000000000000000000001\",\"binary_member_index\":0,\"type_instantiation\":[],\"return_types\":[],\"parameters\":[],\"locals_types\":[],\"is_native\":false},\"gas_left\":800}}\n",
            "{\"Instruction\":{\"type_parameters\":[],\"pc\":0,\"gas_left\":800,\"instruction\":\"LD_CONST\"}}\n",
            "{\"CloseFrame\":{\"frame_id\":1,\"return_\":[],\"gas_left\":700}}\n",
        )
    }

    fn fake_aptos(sandbox: &Sandbox) {
        let fixture_trace = sandbox.bin.join("fixture-trace.json");
        fs::write(&fixture_trace, unzstd(&fixture().join("trace.json.zst"))).unwrap();
        let version_one = sandbox.bin.join("version-one.json");
        fs::write(&version_one, version_one_trace()).unwrap();
        let masm_dir = fixture()
            .join("0x0000000000000000000000000000000000000000000000000000000000000001/bytecode");
        write_script(
            &sandbox.bin,
            "aptos",
            &format!(
                "if [ \"$1\" = --version ]; then echo 'aptos 0.0.0-test'; exit 0; fi\n\
                 cmd=\"$1 $2\"; trace=; mv=; outdir=; txn=; net=\n\
                 while [ $# -gt 0 ]; do\n\
                   case \"$1\" in\n\
                     --trace) trace=\"$2\"; shift ;;\n\
                     --bytecode-path) mv=\"$2\"; shift ;;\n\
                     --output-dir) outdir=\"$2\"; shift ;;\n\
                     --txn-id) txn=\"$2\"; shift ;;\n\
                     --network) net=\"$2\"; shift ;;\n\
                   esac\n\
                   shift\n\
                 done\n\
                 case \"$cmd\" in\n\
                 'move replay')\n\
                   if [ \"$txn\" = 1 ] || [ \"$net\" = testnet ]; then\n\
                     cp '{}' \"$trace\"\n\
                   else\n\
                     cp '{}' \"$trace\"\n\
                   fi\n\
                   exit 0 ;;\n\
                 'move disassemble') m=$(basename \"$mv\" .mv); cp '{}'/\"$m.mv.masm\" \"$outdir/\"; exit 0 ;;\n\
                 esac\nexit 2\n",
                version_one.display(),
                fixture_trace.display(),
                masm_dir.display()
            ),
        );
        write_script(
            &sandbox.bin,
            "curl",
            "printf '{\"bytecode\":\"0xa11ceb0b\"}'\n",
        );
    }

    fn container(out: &Path) -> PathBuf {
        let cts: Vec<PathBuf> = fs::read_dir(out)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "ct"))
            .collect();
        assert_eq!(cts.len(), 1, "{cts:?}");
        cts.into_iter().next().unwrap()
    }

    fn recording(ct: &Path) -> (Vec<String>, Vec<(PathBuf, i64)>) {
        let doc = codetracer_move_recorder::positions::container_positions(ct).unwrap();
        let names = doc["calls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["function"].as_str().unwrap().to_string())
            .collect();
        let paths: Vec<PathBuf> = doc["paths"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| PathBuf::from(p.as_str().unwrap()))
            .collect();
        let steps = doc["pathId"]
            .as_array()
            .unwrap()
            .iter()
            .zip(doc["line"].as_array().unwrap())
            .map(|(p, l)| {
                (
                    paths[p.as_u64().unwrap() as usize].clone(),
                    l.as_i64().unwrap(),
                )
            })
            .collect();
        (names, steps)
    }

    fn aptos_replay(
        sb: &Sandbox,
        version: &str,
        network: &str,
        out: &Path,
        extra: &[&str],
    ) -> Output {
        let aptos_cli = sb.bin.join("aptos");
        let mut args = vec![
            "aptos-replay",
            "--txn-version",
            version,
            "--network",
            network,
            "--aptos-cli",
            aptos_cli.to_str().unwrap(),
            "--replay-dir",
            sb.kept.to_str().unwrap(),
            "--out-dir",
            out.to_str().unwrap(),
        ];
        args.extend_from_slice(extra);
        sb.run(&args)
    }

    #[test]
    fn a_kept_replay_dir_records_the_version_that_was_asked_for() {
        let _nim = NIM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let sb = Sandbox::new();
        fake_aptos(&sb);
        fs::write(sb.kept.join("user-kept.txt"), b"keep me").unwrap();
        let first_out = sb.out("out-fixture");
        let first = aptos_replay(&sb, FIXTURE_VERSION, "mainnet", &first_out, &[]);
        assert!(
            first.status.success(),
            "first aptos-replay should succeed; stderr: {}",
            String::from_utf8_lossy(&first.stderr)
        );
        let (first_names, first_steps) = recording(&container(&first_out));
        assert!(
            first_names
                .iter()
                .any(|n| n.contains("aptos_account::transfer")),
            "{first_names:?}"
        );
        assert!(first_steps.len() > 1, "{first_steps:?}");

        let second_out = sb.out("out-version-1");
        let second = aptos_replay(
            &sb,
            "1",
            "mainnet",
            &second_out,
            &["--recording-id", RECORDING_ID],
        );
        assert!(
            !second.status.success(),
            "asking for version 1 of a folder kept for {FIXTURE_VERSION} must fail; stderr: {}",
            String::from_utf8_lossy(&second.stderr)
        );
        let stderr = String::from_utf8_lossy(&second.stderr);
        assert!(
            stderr.contains(FIXTURE_VERSION) && stderr.contains('1'),
            "the error must name both versions; {stderr}"
        );
        assert_eq!(
            fs::read(sb.kept.join("user-kept.txt")).unwrap(),
            b"keep me",
            "a file the user already had must not be deleted"
        );
    }

    #[test]
    fn a_kept_replay_dir_records_the_network_that_was_asked_for() {
        let _nim = NIM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let sb = Sandbox::new();
        fake_aptos(&sb);
        let first_out = sb.out("out-mainnet");
        let first = aptos_replay(&sb, FIXTURE_VERSION, "mainnet", &first_out, &[]);
        assert!(
            first.status.success(),
            "mainnet aptos-replay should succeed; stderr: {}",
            String::from_utf8_lossy(&first.stderr)
        );

        let second_out = sb.out("out-testnet");
        let second = aptos_replay(
            &sb,
            FIXTURE_VERSION,
            "testnet",
            &second_out,
            &["--recording-id", RECORDING_ID],
        );
        assert!(
            !second.status.success(),
            "asking for testnet of a folder kept for mainnet must fail; stderr: {}",
            String::from_utf8_lossy(&second.stderr)
        );
        let stderr = String::from_utf8_lossy(&second.stderr);
        assert!(
            stderr.contains("mainnet") && stderr.contains("testnet"),
            "the error must name both networks; {stderr}"
        );
        assert!(sb.kept.is_dir());
    }

    fn rejected_trace() -> &'static str {
        version_one_trace()
    }

    fn fake_aptos_fails_once_then_succeeds(sandbox: &Sandbox) {
        let fixture_trace = sandbox.bin.join("fixture-trace.json");
        fs::write(&fixture_trace, unzstd(&fixture().join("trace.json.zst"))).unwrap();
        let rejected = sandbox.bin.join("rejected.json");
        fs::write(&rejected, rejected_trace()).unwrap();
        let stamp = sandbox.bin.join("replay-count");
        fs::write(&stamp, b"0").unwrap();
        let masm_dir = fixture()
            .join("0x0000000000000000000000000000000000000000000000000000000000000001/bytecode");
        write_script(
            &sandbox.bin,
            "aptos",
            &format!(
                "if [ \"$1\" = --version ]; then echo 'aptos 0.0.0-test'; exit 0; fi\n\
                 cmd=\"$1 $2\"; trace=; mv=; outdir=\n\
                 while [ $# -gt 0 ]; do\n\
                   case \"$1\" in\n\
                     --trace) trace=\"$2\"; shift ;;\n\
                     --bytecode-path) mv=\"$2\"; shift ;;\n\
                     --output-dir) outdir=\"$2\"; shift ;;\n\
                   esac\n\
                   shift\n\
                 done\n\
                 case \"$cmd\" in\n\
                 'move replay')\n\
                   n=$(cat '{stamp}')\n\
                   n=$((n + 1))\n\
                   echo \"$n\" > '{stamp}'\n\
                   if [ \"$n\" = 1 ]; then\n\
                     cp '{rejected}' \"$trace\"\n\
                     echo 'replay diverged' >&2\n\
                     exit 1\n\
                   fi\n\
                   cp '{fixture}' \"$trace\"\n\
                   exit 0 ;;\n\
                 'move disassemble') m=$(basename \"$mv\" .mv); cp '{masm}'/\"$m.mv.masm\" \"$outdir/\"; exit 0 ;;\n\
                 esac\nexit 2\n",
                stamp = stamp.display(),
                rejected = rejected.display(),
                fixture = fixture_trace.display(),
                masm = masm_dir.display()
            ),
        );
        write_script(
            &sandbox.bin,
            "curl",
            "printf '{\"bytecode\":\"0xa11ceb0b\"}'\n",
        );
    }

    #[test]
    fn a_failed_replay_does_not_leave_a_reusable_trace() {
        let _nim = NIM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let sb = Sandbox::new();
        fake_aptos_fails_once_then_succeeds(&sb);

        let first_out = sb.out("out-failed");
        let first = aptos_replay(&sb, FIXTURE_VERSION, "mainnet", &first_out, &[]);
        assert!(
            !first.status.success(),
            "the first replay must fail; stderr: {}",
            String::from_utf8_lossy(&first.stderr)
        );

        let second_out = sb.out("out-retry");
        let second = aptos_replay(&sb, FIXTURE_VERSION, "mainnet", &second_out, &[]);
        assert!(
            second.status.success(),
            "the second replay should retry and succeed; stderr: {}",
            String::from_utf8_lossy(&second.stderr)
        );
        let (names, _) = recording(&container(&second_out));
        assert!(
            names.iter().any(|n| n.contains("aptos_account::transfer")),
            "the retry must convert the successful replay, not the rejected trace; {names:?}"
        );
        // CONTROL: the rejected first-run trace never entered aptos_account;
        // the successful fixture still calls chain_id::get as part of the
        // transfer.
        assert!(
            names.iter().any(|n| n.contains("chain_id::get")),
            "the successful fixture still calls chain_id::get; {names:?}"
        );
    }

    #[test]
    fn convert_divergent_trace_records_the_failed_runs_trace() {
        let _nim = NIM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let sb = Sandbox::new();
        fake_aptos_fails_once_then_succeeds(&sb);

        let first_out = sb.out("out-failed");
        let first = aptos_replay(&sb, FIXTURE_VERSION, "mainnet", &first_out, &[]);
        assert!(!first.status.success());

        let second_out = sb.out("out-divergent");
        let second = aptos_replay(
            &sb,
            FIXTURE_VERSION,
            "mainnet",
            &second_out,
            &["--convert-divergent-trace"],
        );
        assert!(
            second.status.success(),
            "--convert-divergent-trace should convert the leftover trace; stderr: {}",
            String::from_utf8_lossy(&second.stderr)
        );
        let (names, _) = recording(&container(&second_out));
        assert!(
            names.iter().any(|n| n.contains("chain_id::get")),
            "the divergent trace must be the one converted; {names:?}"
        );
        assert!(
            !names.iter().any(|n| n.contains("aptos_account::transfer")),
            "the successful fixture must not be replayed when converting the divergent trace; {names:?}"
        );

        // A plain run afterwards still sees a failed run's trace: it replays
        // again instead of converting that trace as a finished replay.
        let third_out = sb.out("out-after-divergent");
        let third = aptos_replay(&sb, FIXTURE_VERSION, "mainnet", &third_out, &[]);
        assert!(
            third.status.success(),
            "the plain run replays again; stderr: {}",
            String::from_utf8_lossy(&third.stderr)
        );
        let (names, _) = recording(&container(&third_out));
        assert!(
            names.iter().any(|n| n.contains("aptos_account::transfer")),
            "the plain run must record the new replay, not the failed trace; {names:?}"
        );
        // CONTROL: the stand-in replayed a second time.
        assert_eq!(
            fs::read_to_string(sb.bin.join("replay-count"))
                .unwrap()
                .trim(),
            "2"
        );
    }

    #[test]
    fn a_failed_run_never_marks_another_runs_trace_as_its_own() {
        let _nim = NIM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let sb = Sandbox::new();
        // Another transaction's run was interrupted after its trace was
        // written: its trace and its in-progress mark are in the folder.
        fs::write(sb.kept.join("trace.json"), rejected_trace()).unwrap();
        fs::write(
            sb.kept.join("replay.in-progress"),
            r#"{"network":"mainnet","transaction":"7","version":"7"}"#,
        )
        .unwrap();
        // This run's tool fails before it writes a trace (a network error).
        write_script(
            &sb.bin,
            "aptos",
            "if [ \"$1\" = --version ]; then echo 'aptos 0.0.0-test'; exit 0; fi\n\
             echo 'connection refused' >&2\nexit 1\n",
        );
        let first = aptos_replay(&sb, FIXTURE_VERSION, "mainnet", &sb.out("out-first"), &[]);
        assert!(!first.status.success());
        assert!(
            !sb.kept.join("trace.json.failed").exists(),
            "a run that wrote no trace marks nothing as its failed trace"
        );
        let out = sb.out("out-divergent");
        let second = aptos_replay(
            &sb,
            FIXTURE_VERSION,
            "mainnet",
            &out,
            &["--convert-divergent-trace"],
        );
        assert!(
            !second.status.success(),
            "the other transaction's trace must not be converted as this one's; stderr: {}",
            String::from_utf8_lossy(&second.stderr)
        );
        assert!(
            !out.exists() || fs::read_dir(&out).unwrap().next().is_none(),
            "no recording may be written"
        );
    }

    #[test]
    fn kept_artifacts_stay_at_the_replay_dir_top_and_record_identity() {
        let _nim = NIM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let sb = Sandbox::new();
        fake_aptos(&sb);
        let out = sb.out("out-layout");
        let output = aptos_replay(&sb, FIXTURE_VERSION, "mainnet", &out, &[]);
        assert!(
            output.status.success(),
            "aptos-replay should succeed; stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            sb.kept.join("trace.json").is_file(),
            "trace.json must stay at the replay dir top; listing={:?}",
            fs::read_dir(&sb.kept)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect::<Vec<_>>()
        );
        assert!(
            sb.kept
                .join("0x0000000000000000000000000000000000000000000000000000000000000001")
                .is_dir(),
            "module bytecode must stay at <replay-dir>/0x..."
        );
        // CONTROL: pull request #20 nests artifacts under <network>/<version>/.
        assert!(
            !sb.kept.join("mainnet").exists(),
            "kept layout must not grow a network folder"
        );
        let identity = sb.kept.join("replay.json");
        assert!(
            identity.is_file(),
            "network, transaction and version must be written beside the artifacts"
        );
        let text = fs::read_to_string(&identity).unwrap();
        assert!(text.contains("mainnet"), "{text}");
        assert!(text.contains(FIXTURE_VERSION), "{text}");
    }

    #[test]
    fn a_kept_replay_dir_refuses_a_different_version_and_names_both() {
        let _nim = NIM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let sb = Sandbox::new();
        fake_aptos(&sb);
        let first_out = sb.out("out-fixture");
        let first = aptos_replay(&sb, FIXTURE_VERSION, "mainnet", &first_out, &[]);
        assert!(
            first.status.success(),
            "{}",
            String::from_utf8_lossy(&first.stderr)
        );

        let second_out = sb.out("out-version-1");
        let second = aptos_replay(&sb, "1", "mainnet", &second_out, &[]);
        assert!(
            !second.status.success(),
            "reusing a kept folder for another version must fail; stderr: {}",
            String::from_utf8_lossy(&second.stderr)
        );
        let stderr = String::from_utf8_lossy(&second.stderr);
        assert!(
            stderr.contains(FIXTURE_VERSION) && stderr.contains('1'),
            "the error must name both versions; {stderr}"
        );
    }

    #[test]
    fn a_kept_folder_without_identity_is_refused_and_left_in_place() {
        let _nim = NIM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let sb = Sandbox::new();
        fake_aptos(&sb);
        // An older kept folder: trace and module dirs, no identity file.
        fs::write(
            sb.kept.join("trace.json"),
            unzstd(&fixture().join("trace.json.zst")),
        )
        .unwrap();
        let src =
            fixture().join("0x0000000000000000000000000000000000000000000000000000000000000001");
        let dst = sb
            .kept
            .join("0x0000000000000000000000000000000000000000000000000000000000000001");
        copy_dir(&src, &dst);

        let out = sb.out("out-legacy");
        // Asked for another version than the one the folder holds: the
        // folder does not say which it holds, so it is refused, not reused.
        let output = aptos_replay(&sb, "2", "mainnet", &out, &[]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success(),
            "an unidentified folder must be refused"
        );
        assert!(
            stderr.contains("replay.json") && stderr.contains("unknown"),
            "the refusal says why; {stderr}"
        );
        assert!(
            !out.exists() || fs::read_dir(&out).unwrap().next().is_none(),
            "no recording may be written"
        );
        // CONTROL: the folder's content is not deleted.
        assert!(sb.kept.join("trace.json").is_file());
        assert!(dst.join("bytecode").is_dir());
    }

    fn copy_dir(src: &Path, dst: &Path) {
        fs::create_dir_all(dst).unwrap();
        for entry in fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            let to = dst.join(entry.file_name());
            if entry.path().is_dir() {
                copy_dir(&entry.path(), &to);
            } else {
                fs::copy(entry.path(), to).unwrap();
            }
        }
    }

    #[test]
    fn convert_divergent_trace_refuses_another_version() {
        let _nim = NIM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let sb = Sandbox::new();
        fake_aptos_fails_once_then_succeeds(&sb);
        let first_out = sb.out("out-failed");
        let first = aptos_replay(&sb, "1", "mainnet", &first_out, &[]);
        assert!(!first.status.success());

        let second_out = sb.out("out-other-version");
        let second = aptos_replay(
            &sb,
            FIXTURE_VERSION,
            "mainnet",
            &second_out,
            &["--convert-divergent-trace"],
        );
        assert!(
            !second.status.success(),
            "converting a leftover from another version must fail; stderr: {}",
            String::from_utf8_lossy(&second.stderr)
        );
        let stderr = String::from_utf8_lossy(&second.stderr);
        assert!(
            stderr.contains('1') && stderr.contains(FIXTURE_VERSION),
            "the error must name both versions; {stderr}"
        );
    }

    #[test]
    fn cached_aptos_modules_are_not_reused_for_another_version_without_the_trace() {
        let _nim = NIM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let sb = Sandbox::new();
        fake_aptos(&sb);
        let first_out = sb.out("out-fixture");
        let first = aptos_replay(&sb, FIXTURE_VERSION, "mainnet", &first_out, &[]);
        assert!(
            first.status.success(),
            "{}",
            String::from_utf8_lossy(&first.stderr)
        );
        fs::remove_file(sb.kept.join("trace.json")).unwrap();
        assert!(
            sb.kept
                .join("0x0000000000000000000000000000000000000000000000000000000000000001")
                .is_dir(),
            "the first run must have cached modules"
        );

        let second_out = sb.out("out-version-1");
        let second = aptos_replay(&sb, "1", "mainnet", &second_out, &[]);
        assert!(
            !second.status.success(),
            "cached modules must not be reused for another version; stderr: {}",
            String::from_utf8_lossy(&second.stderr)
        );
        let stderr = String::from_utf8_lossy(&second.stderr);
        assert!(
            stderr.contains(FIXTURE_VERSION) && stderr.contains('1'),
            "the error must name both versions; {stderr}"
        );
    }

    #[test]
    fn an_interrupted_aptos_replay_is_not_treated_as_an_older_folder() {
        let _nim = NIM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let sb = Sandbox::new();
        fake_aptos(&sb);
        fs::write(sb.kept.join("trace.json"), version_one_trace()).unwrap();
        fs::write(
            sb.kept.join("replay.in-progress"),
            format!(
                "{{\"network\":\"mainnet\",\"transaction\":\"{FIXTURE_VERSION}\",\"version\":\"{FIXTURE_VERSION}\"}}"
            ),
        )
        .unwrap();
        let out = sb.out("out-interrupted");
        let output = aptos_replay(&sb, FIXTURE_VERSION, "mainnet", &out, &[]);
        assert!(
            output.status.success(),
            "an interrupted folder should be replayed again; stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let (names, _) = recording(&container(&out));
        assert!(
            names.iter().any(|n| n.contains("aptos_account::transfer")),
            "the interrupted leftover was converted; {names:?}"
        );
    }
}
