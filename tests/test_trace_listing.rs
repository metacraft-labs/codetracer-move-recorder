//! A frame whose instructions have no source position steps through a
//! listing of the instructions its trace shows: one step per instruction,
//! VM values kept, and the listing carried in the recording's `files/`.

mod common;

use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use codetracer_trace_types::TraceLowLevelEvent;
use codetracer_trace_writer_nim::non_streaming_trace_writer::NonStreamingTraceWriter;

use codetracer_move_recorder::converter::{self, ConverterOptions};
use codetracer_move_recorder::source_map::SourceMapResolver;

static NIM_TEST_LOCK: Mutex<()> = Mutex::new(());

fn open(frame_id: u64, address: &str, module: &str, function: &str, native: bool) -> String {
    format!(
        r#"{{"OpenFrame":{{"frame":{{"frame_id":{frame_id},"function_name":"{function}","module":{{"address":"{address}","name":"{module}"}},"type_instantiation":[],"parameters":[],"return_types":[],"locals_types":[],"is_native":{native}}},"gas_left":1000}}}}"#
    )
}

fn close(frame_id: u64) -> String {
    format!(r#"{{"CloseFrame":{{"frame_id":{frame_id},"return_":[],"gas_left":1}}}}"#)
}

fn instr(pc: u64, op: &str) -> String {
    format!(
        r#"{{"Instruction":{{"type_parameters":[],"pc":{pc},"gas_left":900,"instruction":"{op}"}}}}"#
    )
}

fn push(value: u64) -> String {
    format!(
        r#"{{"Effect":{{"Push":{{"RuntimeValue":{{"value":{{"type":"U64","value":{value}}}}}}}}}}}"#
    )
}

fn ndjson(lines: &[String]) -> String {
    std::iter::once(r#"{"version":3}"#.to_string())
        .chain(lines.iter().cloned())
        .collect::<Vec<_>>()
        .join("\n")
}

/// A step as the writer received it: its file, its line and the names of
/// the values written after it.
#[derive(Debug, Clone, PartialEq)]
struct Step {
    path: String,
    line: i64,
    vars: Vec<String>,
}

fn steps(events: &[TraceLowLevelEvent]) -> Vec<Step> {
    let mut paths = Vec::new();
    let mut names = Vec::new();
    let mut steps: Vec<Step> = Vec::new();
    for event in events {
        match event {
            // Path ids are handed out in first-registration order.
            TraceLowLevelEvent::Path(p) => {
                let p = p.display().to_string();
                if !paths.contains(&p) {
                    paths.push(p);
                }
            }
            TraceLowLevelEvent::VariableName(n) => names.push(n.clone()),
            TraceLowLevelEvent::Step(s) => steps.push(Step {
                path: paths[s.path_id.0].clone(),
                line: s.line.0,
                vars: Vec::new(),
            }),
            TraceLowLevelEvent::Value(v) => {
                if let Some(step) = steps.last_mut() {
                    step.vars.push(names[v.variable_id.0].clone());
                }
            }
            _ => {}
        }
    }
    steps
}

fn convert(trace: &str, source_map: &SourceMapResolver) -> Vec<TraceLowLevelEvent> {
    let _nim = NIM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut writer = NonStreamingTraceWriter::new("shop.move", &[]);
    converter::convert_trace_into_writer_with_options(
        trace.as_bytes(),
        source_map,
        Path::new("shop.move"),
        &mut writer,
        ConverterOptions::default(),
    )
    .expect("conversion succeeds");
    writer.events
}

/// Convert into a bundle folder and return it.
fn bundle(trace: &str) -> tempfile::TempDir {
    let _nim = NIM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let out = tempfile::tempdir().unwrap();
    converter::convert_trace(
        trace.as_bytes(),
        &SourceMapResolver::empty(),
        Path::new("shop.move"),
        out.path(),
    )
    .expect("conversion succeeds");
    out
}

const COIN: &str = "listings/0x2/coin.listing";

fn split() -> Vec<String> {
    vec![
        open(2, "0x2", "coin", "split", false),
        instr(0, "CopyLoc[0](Arg0: u64)"),
        push(7),
        instr(1, "LdU64(1)"),
        push(1),
        instr(2, "Ret"),
        close(2),
    ]
}

#[test]
fn a_frame_without_positions_steps_through_the_instructions_its_trace_shows() {
    let mut lines = vec![open(1, "0x2", "coin", "split", false)];
    lines.extend(split().into_iter().skip(1));
    let last = lines.len() - 1;
    lines[last] = close(1);
    let trace = ndjson(&lines);
    let got = steps(&convert(&trace, &SourceMapResolver::empty()));
    let on_listing: Vec<(String, i64)> = got
        .iter()
        .filter(|s| s.path == COIN)
        .map(|s| (s.path.clone(), s.line))
        .collect();
    // One step per instruction; the first is the frame's own step.
    assert_eq!(
        on_listing,
        [(COIN, 5), (COIN, 6), (COIN, 7)].map(|(p, l)| (p.to_string(), l)),
        "{got:?}"
    );
    // The VM's values are the content of a listing step.
    assert!(
        got.iter()
            .filter(|s| s.path == COIN)
            .any(|s| s.vars.contains(&"stack_top".to_string())),
        "{got:?}"
    );

    // The listing is the trace's own text, in the recording's files/.
    let out = bundle(&trace);
    let text = std::fs::read_to_string(out.path().join("files").join(COIN)).unwrap();
    assert_eq!(
        text,
        "// 0x2::coin: the instructions this recording ran, as its trace names them.\n\
         // The trace carries no source positions for this module.\n\
         \n\
         fun split\n    0: CopyLoc[0](Arg0: u64)\n    1: LdU64(1)\n    2: Ret\n"
    );
    // CONTROL: a listing line is the instruction its step stands for.
    assert_eq!(text.lines().nth(6 - 1), Some("    1: LdU64(1)"));
}

#[test]
fn a_call_from_a_mapped_frame_into_one_without_goes_there_and_back() {
    let source_map = SourceMapResolver::from_entries(vec![
        ("shop".to_string(), 0, "shop.move".to_string(), 10),
        ("shop".to_string(), 1, "shop.move".to_string(), 11),
    ]);
    let mut lines = vec![open(1, "0x0", "shop", "buy", false), instr(0, "Call split")];
    lines.extend(split());
    lines.extend([instr(1, "Ret"), close(1)]);
    let got: Vec<(String, i64)> = steps(&convert(&ndjson(&lines), &source_map))
        .into_iter()
        .map(|s| (s.path, s.line))
        .collect();
    let want: Vec<(String, i64)> = [
        ("shop.move", 10),
        (COIN, 5),
        (COIN, 6),
        (COIN, 7),
        ("shop.move", 11),
    ]
    .map(|(p, l)| (p.to_string(), l))
    .into();
    assert_eq!(got, want);
}

#[test]
fn a_native_without_instructions_has_no_step_and_no_listing() {
    let lines = vec![
        open(1, "0x2", "coin", "split", false),
        instr(0, "Call emit"),
        open(2, "0x2", "event", "emit", true),
        close(2),
        instr(1, "Ret"),
        close(1),
    ];
    let trace = ndjson(&lines);
    let got = steps(&convert(&trace, &SourceMapResolver::empty()));
    assert!(got.iter().all(|s| !s.path.contains("event")), "{got:?}");
    let out = bundle(&trace);
    assert!(!out.path().join("files/listings/0x2/event.listing").exists());
    // CONTROL: the caller's listing is there.
    assert!(out.path().join("files").join(COIN).is_file());
}

#[test]
fn two_packages_with_one_module_name_get_two_listings() {
    let lines = vec![
        open(1, "0xa", "m", "f", false),
        instr(0, "Call g"),
        open(2, "0xb", "m", "g", false),
        instr(0, "Ret"),
        close(2),
        instr(1, "Ret"),
        close(1),
    ];
    let out = bundle(&ndjson(&lines));
    let a = std::fs::read_to_string(out.path().join("files/listings/0xa/m.listing")).unwrap();
    let b = std::fs::read_to_string(out.path().join("files/listings/0xb/m.listing")).unwrap();
    assert!(a.contains("fun f") && !a.contains("fun g"), "{a}");
    assert!(b.contains("fun g") && !b.contains("fun f"), "{b}");
}

#[test]
fn names_from_the_trace_cannot_leave_the_listings_folder() {
    let lines = vec![
        open(1, "0x../../x", "../../evil", "f", false),
        instr(0, "Ret"),
        close(1),
    ];
    let trace = ndjson(&lines);
    let got = steps(&convert(&trace, &SourceMapResolver::empty()));
    let listing = got
        .iter()
        .map(|s| PathBuf::from(&s.path))
        .find(|p| p.extension().is_some_and(|e| e == "listing"))
        .expect("a listing step");
    assert!(listing.starts_with("listings"), "{listing:?}");
    assert!(
        listing
            .components()
            .all(|c| matches!(c, Component::Normal(_))),
        "{listing:?}"
    );
    let out = bundle(&trace);
    assert!(out.path().join("files").join(&listing).is_file());
    // Nothing was written outside the recording's folder.
    assert!(!out.path().parent().unwrap().join("evil.listing").exists());
}

#[test]
fn a_mapped_function_keeps_its_source_where_one_instruction_has_no_position() {
    // pc 1 of buy has no position; buy has positions elsewhere.
    let source_map = SourceMapResolver::from_entries(vec![
        ("shop".to_string(), 0, "shop.move".to_string(), 10),
        ("shop".to_string(), 2, "shop.move".to_string(), 12),
    ]);
    let lines = vec![
        open(1, "0x0", "shop", "buy", false),
        instr(0, "LdU64(1)"),
        instr(1, "Pop"),
        instr(2, "Ret"),
        close(1),
    ];
    let got = steps(&convert(&ndjson(&lines), &source_map));
    assert!(got.iter().all(|s| s.path == "shop.move"), "{got:?}");
    // CONTROL: the positioned lines are there.
    assert!(got.iter().any(|s| s.line == 12), "{got:?}");
}

/// What the writer saw, in order: a step's `(path, line)` or a call's
/// function name.
fn sequence(events: &[TraceLowLevelEvent]) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    let mut functions: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for event in events {
        match event {
            TraceLowLevelEvent::Path(p) => {
                let p = p.display().to_string();
                if !paths.contains(&p) {
                    paths.push(p);
                }
            }
            TraceLowLevelEvent::Function(f) => functions.push(f.name.clone()),
            TraceLowLevelEvent::Step(s) => out.push(format!("{}:{}", paths[s.path_id.0], s.line.0)),
            TraceLowLevelEvent::Call(c) => out.push(format!("call {}", functions[c.function_id.0])),
            _ => {}
        }
    }
    out
}

#[test]
fn a_frame_that_calls_before_its_first_instruction_steps_on_its_header_first() {
    // init opens and calls the native object::new before its first
    // instruction.  A call without a step of its own is placed at the
    // last step, so that step has to be init's, not one of a frame
    // further out.
    let init = "listings/0x0/m.listing";
    let lines = vec![
        open(1, "0x0", "m", "init", false),
        open(2, "0x2", "object", "new", true),
        close(2),
        instr(0, "Pack"),
        instr(1, "Ret"),
        close(1),
    ];
    let seq = sequence(&convert(&ndjson(&lines), &SourceMapResolver::empty()));
    let new = seq
        .iter()
        .position(|e| e == "call new")
        .expect("new is called");
    let init_call = seq
        .iter()
        .position(|e| e == "call init")
        .expect("init is called");
    assert!(init_call < new, "{seq:?}");
    // `fun init` is line 4 of the listing.
    assert_eq!(
        seq[init_call + 1..new],
        [format!("{init}:4")],
        "init's own step sits between its call and new's: {seq:?}"
    );
    // CONTROL: init's instructions step after the call, one each.
    assert_eq!(
        seq[new + 1..],
        [format!("{init}:5"), format!("{init}:6")],
        "{seq:?}"
    );
}

fn write_local(index: u64, value: u64) -> String {
    format!(
        r#"{{"Effect":{{"Write":{{"location":{{"Local":[0,{index}]}},"root_value_after_write":{{"RuntimeValue":{{"value":{{"type":"U64","value":{value}}}}}}}}}}}}}"#
    )
}

#[test]
fn a_frame_that_runs_no_instruction_keeps_its_values_on_its_header() {
    // The frame records a value, calls a native and records another, and
    // runs no instruction of its own.
    let lines = vec![
        open(1, "0x0", "m", "f", false),
        write_local(0, 42),
        open(2, "0x2", "dynamic_field", "add", true),
        close(2),
        write_local(1, 7),
        close(1),
    ];
    let trace = ndjson(&lines);
    let got = steps(&convert(&trace, &SourceMapResolver::empty()));
    let on_header: Vec<&Step> = got
        .iter()
        .filter(|s| s.path == "listings/0x0/m.listing" && s.line == 4)
        .collect();
    assert_eq!(on_header.len(), 1, "{got:?}");
    assert_eq!(on_header[0].vars, ["local_0", "local_1"], "{got:?}");
    let out = bundle(&trace);
    let text = std::fs::read_to_string(out.path().join("files/listings/0x0/m.listing")).unwrap();
    assert_eq!(text.lines().nth(3), Some("fun f"));
    // CONTROL: the native has no listing.
    assert!(!out.path().join("files/listings/0x2").exists());
}

#[test]
fn a_line_break_in_a_traced_instruction_stays_on_its_line() {
    let lines = vec![
        open(1, "0x0", "m", "f", false),
        instr(0, "A\\nB"),
        instr(1, "Ret"),
        close(1),
    ];
    let out = bundle(&ndjson(&lines));
    let text = std::fs::read_to_string(out.path().join("files/listings/0x0/m.listing")).unwrap();
    assert_eq!(text.lines().nth(4), Some("    0: A B"), "{text}");
    assert_eq!(text.lines().nth(5), Some("    1: Ret"), "{text}");
}

#[test]
fn two_module_names_that_differ_only_in_dropped_characters_get_two_listings() {
    let lines = vec![
        open(1, "0x0", "m-x", "f", false),
        instr(0, "Call g"),
        open(2, "0x0", "m.x", "g", false),
        instr(0, "Ret"),
        close(2),
        instr(1, "Ret"),
        close(1),
    ];
    let out = bundle(&ndjson(&lines));
    let dir = out.path().join("files/listings/0x0");
    let mut texts: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
        .collect();
    texts.sort();
    assert_eq!(texts.len(), 2, "{texts:?}");
    assert!(
        texts
            .iter()
            .any(|t| t.contains("fun f") && !t.contains("fun g")),
        "{texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|t| t.contains("fun g") && !t.contains("fun f")),
        "{texts:?}"
    );
    // CONTROL: a clean name keeps its plain file name.
    let clean = bundle(&ndjson(&[
        open(1, "0x0", "mx", "f", false),
        instr(0, "Ret"),
        close(1),
    ]));
    assert!(clean.path().join("files/listings/0x0/mx.listing").is_file());
}
