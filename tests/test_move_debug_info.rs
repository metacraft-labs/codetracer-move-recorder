//! The debug-info loader as the converter consumes it: a local package's
//! `build/<Package>/debug_info/<Module>.json` sidecars, Aptos `.masm`
//! disassembly, and the address / line-table helpers they share.
//!
//! The package here is written by the test: two modules, `shop` and
//! `pricing`, with debug info whose byte ranges are computed from the
//! source text, so every expected line and column is read off the text
//! rather than taken from the loader under test.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use codetracer_trace_types::TraceLowLevelEvent;
use codetracer_trace_writer_nim::NimTraceReaderHandle;
use codetracer_trace_writer_nim::non_streaming_trace_writer::NonStreamingTraceWriter;

use codetracer_move_recorder::converter::{self, ConverterOptions};
use codetracer_move_recorder::move_debug_info::{
    DebugInfo, compute_line_lengths, normalize_address, parse_aptos_disassembly,
};
use codetracer_move_recorder::source_map::SourceMapResolver;

/// The Nim runtime behind the bundle writer and reader is process-global;
/// tests that touch it run one at a time.
static NIM_TEST_LOCK: Mutex<()> = Mutex::new(());

const SHOP: &str = "\
module 0x0::shop {
    use 0x0::pricing;

    public fun buy(n: u64): u64 {
        let cost = pricing::price(n);
        cost
    }
}
";

const PRICING: &str = "\
module 0x0::pricing {
    public fun price(base: u64): u64 {
        let total = base + 1;
        total
    }
}
";

/// Byte offset of the first occurrence of `needle` in `text`.
fn at(text: &str, needle: &str) -> u32 {
    text.find(needle)
        .unwrap_or_else(|| panic!("{needle:?} not in text")) as u32
}

/// The 1-based (line, column) of byte `offset` in `text`, computed here.
fn line_col(text: &str, offset: u32) -> (u32, u32) {
    let before = &text[..offset as usize];
    let line = before.matches('\n').count() as u32 + 1;
    let line_start = before.rfind('\n').map_or(0, |i| i + 1) as u32;
    (line, offset - line_start + 1)
}

/// The start of the line holding `needle` (its leading whitespace).
fn line_start_of(text: &str, needle: &str) -> u32 {
    let offset = at(text, needle) as usize;
    text[..offset].rfind('\n').map_or(0, |i| i + 1) as u32
}

fn loc(start: u32, len: u32) -> serde_json::Value {
    serde_json::json!({"file_hash": "00", "start": start, "end": start + len})
}

/// Write the package under `root` and return the path of `shop.move`.
fn write_package(root: &Path) -> PathBuf {
    let sources = root.join("sources");
    let info = root.join("build").join("Shop").join("debug_info");
    std::fs::create_dir_all(&sources).unwrap();
    std::fs::create_dir_all(&info).unwrap();
    std::fs::write(sources.join("shop.move"), SHOP).unwrap();
    std::fs::write(sources.join("pricing.move"), PRICING).unwrap();

    let shop = serde_json::json!({
        "module_name": ["0x0", "shop"],
        "function_map": {
            "0": {
                "definition_location": loc(at(SHOP, "buy"), 3),
                "parameters": [["n#0#0", loc(at(SHOP, "n: u64"), 1)]],
                "locals": [["cost#1#0", loc(at(SHOP, "cost ="), 4)]],
                "code_map": {
                    "0": loc(at(SHOP, "let cost"), 3),
                    // A range that starts exactly where a line starts.
                    "1": loc(line_start_of(SHOP, "        cost\n"), 12),
                }
            },
            // A function whose name range lies outside the text.
            "7": {
                "definition_location": loc(10_000, 4),
                "parameters": [["ghost#0#0", loc(0, 1)]],
                "code_map": {"0": loc(0, 1)}
            }
        }
    });
    let pricing = serde_json::json!({
        "module_name": ["0x0", "pricing"],
        "function_map": {
            "0": {
                "definition_location": loc(at(PRICING, "price"), 5),
                "parameters": [["base#0#0", loc(at(PRICING, "base:"), 4)]],
                "locals": [["total#1#0", loc(at(PRICING, "total ="), 5)]],
                "code_map": {
                    "0": loc(at(PRICING, "let total"), 3),
                    "1": loc(at(PRICING, "total\n"), 5),
                }
            }
        }
    });
    std::fs::write(info.join("shop.json"), shop.to_string()).unwrap();
    std::fs::write(info.join("pricing.json"), pricing.to_string()).unwrap();
    sources.join("shop.move")
}

#[test]
fn a_local_package_is_discovered_from_a_source_file_inside_it() {
    let dir = tempfile::tempdir().unwrap();
    let shop_move = write_package(dir.path());
    let info = DebugInfo::discover(&shop_move);
    assert_eq!(info.module_count(), 2);

    let buy = info.function("shop", 0).expect("shop::buy");
    assert_eq!(buy.name, "buy");
    assert_eq!(buy.definition_line, line_col(SHOP, at(SHOP, "buy")).0);
    // Slots are numbered parameters first, scope suffixes stripped.
    assert_eq!(buy.slot_name(0), Some("n"));
    assert_eq!(buy.slot_name(1), Some("cost"));
    assert_eq!(buy.slot_name(2), None);

    let (line, column) = line_col(SHOP, at(SHOP, "let cost"));
    assert_eq!(buy.pc_to_line(0), Some(line));
    assert_eq!(buy.pc_to_column(0), Some(column));
    assert_eq!(column, 9, "the fixture indents the body by eight spaces");

    // A range starting at a line start is on that line, column 1.
    let (line, column) = line_col(SHOP, line_start_of(SHOP, "        cost\n"));
    assert_eq!(column, 1);
    assert_eq!(buy.pc_to_line(1), Some(line));
    assert_eq!(buy.pc_to_column(1), Some(1));

    // An entry whose name range is not in the text names no function.
    assert!(info.function("shop", 7).is_none());

    assert_eq!(
        info.module_source_path("", "pricing"),
        Some(dir.path().join("sources").join("pricing.move").as_path())
    );
}

/// Convert `trace` against the package's debug info, in memory.
fn convert_in_package(shop_move: &Path, trace: &str) -> Vec<TraceLowLevelEvent> {
    let mut writer = NonStreamingTraceWriter::new("shop", &[]);
    converter::convert_trace_into_writer_with_options(
        trace.as_bytes(),
        &SourceMapResolver::empty(),
        shop_move,
        &mut writer,
        ConverterOptions::default(),
    )
    .expect("conversion succeeds");
    writer.events
}

const SHOP_TRACE: &[&str] = &[
    r#"{"version":3}"#,
    r#"{"OpenFrame":{"frame":{"frame_id":1,"function_name":"buy","module":{"address":"0x0","name":"shop"},"binary_member_index":0,"type_instantiation":[],"parameters":[{"RuntimeValue":{"value":{"type":"U64","value":4}}}],"return_types":[],"locals_types":[],"is_native":false},"gas_left":1000}}"#,
    r#"{"Instruction":{"type_parameters":[],"pc":0,"gas_left":999,"instruction":"CALL"}}"#,
    r#"{"OpenFrame":{"frame":{"frame_id":5,"function_name":"price","module":{"address":"0x0","name":"pricing"},"binary_member_index":0,"type_instantiation":[],"parameters":[{"RuntimeValue":{"value":{"type":"U64","value":4}}}],"return_types":[],"locals_types":[],"is_native":false},"gas_left":990}}"#,
    r#"{"Instruction":{"type_parameters":[],"pc":0,"gas_left":989,"instruction":"ADD"}}"#,
    // A local of a frame that is not on the stack: named as the running
    // frame's slot.
    r#"{"Effect":{"Write":{"location":{"Local":[42,1]},"root_value_after_write":{"RuntimeValue":{"value":{"type":"U64","value":5}}}}}}"#,
    r#"{"CloseFrame":{"frame_id":5,"return_":[{"RuntimeValue":{"value":{"type":"U64","value":5}}}],"gas_left":980}}"#,
    r#"{"CloseFrame":{"frame_id":1,"return_":[],"gas_left":970}}"#,
];

#[test]
fn functions_are_located_in_their_own_module_file_at_their_definition_line() {
    let dir = tempfile::tempdir().unwrap();
    let shop_move = write_package(dir.path());
    let events = convert_in_package(&shop_move, &SHOP_TRACE.join("\n"));

    // Path ids are handed out in first-registration order.
    let mut paths: Vec<PathBuf> = Vec::new();
    for e in &events {
        if let TraceLowLevelEvent::Path(p) = e
            && !paths.contains(p)
        {
            paths.push(p.clone());
        }
    }
    let located: Vec<(String, PathBuf, i64)> = events
        .iter()
        .filter_map(|e| match e {
            TraceLowLevelEvent::Function(f) => {
                Some((f.name.clone(), paths[f.path_id.0].clone(), f.line.0))
            }
            _ => None,
        })
        .collect();
    let pricing_move = dir.path().join("sources").join("pricing.move");
    assert!(
        located.contains(&(
            "pricing::price".to_string(),
            pricing_move,
            line_col(PRICING, at(PRICING, "price")).0 as i64
        )),
        "{located:?}"
    );
    assert!(
        located.contains(&(
            "buy".to_string(),
            shop_move.clone(),
            line_col(SHOP, at(SHOP, "buy")).0 as i64
        )),
        "{located:?}"
    );
}

#[test]
fn a_local_of_a_frame_not_on_the_stack_is_named_by_the_running_frame() {
    let dir = tempfile::tempdir().unwrap();
    let shop_move = write_package(dir.path());
    let events = convert_in_package(&shop_move, &SHOP_TRACE.join("\n"));
    let names: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            TraceLowLevelEvent::VariableName(n) => Some(n.as_str()),
            _ => None,
        })
        .collect();
    // Slot 1 of `pricing::price` is `total`; of `shop::buy`, `cost`.
    assert!(names.contains(&"total"), "{names:?}");
    assert!(!names.contains(&"cost"), "{names:?}");
}

#[test]
fn steps_carry_the_debug_info_column() {
    let dir = tempfile::tempdir().unwrap();
    let shop_move = write_package(dir.path());
    let out = dir.path().join("ct-out");
    let _nim = NIM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    converter::convert_trace_with_options(
        SHOP_TRACE.join("\n").as_bytes(),
        &SourceMapResolver::empty(),
        &shop_move,
        &out,
        ConverterOptions::default().for_ct_record_flow(),
    )
    .expect("conversion succeeds");
    let ct = std::fs::read_dir(&out)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|x| x == "ct"))
        .expect("a .ct container");
    let reader = NimTraceReaderHandle::open(ct.to_str().unwrap()).expect("bundle opens");
    assert!(reader.has_column_aware_steps());
    let paths: Vec<PathBuf> = (0..reader.path_count())
        .map(|id| PathBuf::from(reader.path(id).unwrap()))
        .collect();
    let n = reader.step_count();
    let (mut path_ids, mut lines, mut columns) = (
        vec![0; n as usize],
        vec![0; n as usize],
        vec![0; n as usize],
    );
    reader
        .step_locations_with_columns(0, n, &mut path_ids, &mut lines, &mut columns)
        .unwrap();
    let steps: Vec<(String, u64, u64)> = (0..n as usize)
        .map(|i| {
            let name = paths[path_ids[i] as usize]
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            (name, lines[i], columns[i])
        })
        .collect();
    let (line, column) = line_col(PRICING, at(PRICING, "let total"));
    assert!(
        steps.contains(&("pricing.move".to_string(), line as u64, column as u64)),
        "no step at pricing.move:{line}:{column} in {steps:?}"
    );
    // The entry step is the trace start, on the first instruction's line.
    let (line, _) = line_col(SHOP, at(SHOP, "let cost"));
    assert_eq!(
        (steps[0].0.as_str(), steps[0].1),
        ("shop.move", line as u64),
        "{steps:?}"
    );
}

/// Every step of the bundle written to `out`, as (file name, line, column),
/// read back through the Nim reader.  Callers hold `NIM_TEST_LOCK`.
fn recorded_steps(out: &Path) -> Vec<(String, u64, u64)> {
    let ct = std::fs::read_dir(out)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|x| x == "ct"))
        .expect("a .ct container");
    let reader = NimTraceReaderHandle::open(ct.to_str().unwrap()).expect("bundle opens");
    assert!(reader.has_column_aware_steps());
    let paths: Vec<PathBuf> = (0..reader.path_count())
        .map(|id| PathBuf::from(reader.path(id).unwrap()))
        .collect();
    let n = reader.step_count();
    let (mut path_ids, mut lines, mut columns) = (
        vec![0; n as usize],
        vec![0; n as usize],
        vec![0; n as usize],
    );
    reader
        .step_locations_with_columns(0, n, &mut path_ids, &mut lines, &mut columns)
        .unwrap();
    (0..n as usize)
        .map(|i| {
            let name = paths[path_ids[i] as usize]
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            (name, lines[i], columns[i])
        })
        .collect()
}

#[test]
fn the_trace_starts_in_the_entry_functions_file_at_its_line_and_column() {
    // The bundle is recorded for `pricing.move`, but the trace enters
    // `shop::buy`, whose first instruction is in `shop.move`.
    let dir = tempfile::tempdir().unwrap();
    let shop_move = write_package(dir.path());
    let pricing_move = shop_move.with_file_name("pricing.move");
    let out = dir.path().join("ct-out");
    let _nim = NIM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    converter::convert_trace_with_options(
        SHOP_TRACE.join("\n").as_bytes(),
        &SourceMapResolver::empty(),
        &pricing_move,
        &out,
        ConverterOptions::default().for_ct_record_flow(),
    )
    .expect("conversion succeeds");
    let steps = recorded_steps(&out);

    // The first step is that instruction's position: the entry function's
    // file, at the line and column its debug info gives.
    let (line, column) = line_col(SHOP, at(SHOP, "let cost"));
    assert_eq!(
        steps.first(),
        Some(&("shop.move".to_string(), line as u64, column as u64)),
        "{steps:?}"
    );
    // That step is the trace start's; the entry function's first
    // instruction has a step of its own at the same position (where its
    // arguments stand), and adds no third.
    assert_eq!(
        steps.iter().filter(|s| s.0 == "shop.move").count(),
        2,
        "{steps:?}"
    );
    assert_eq!(steps[0], steps[1], "{steps:?}");
    // CONTROL: a start written at column 1 or on the recorded file is
    // distinguishable from the expected position.
    assert_ne!(column, 1);
    assert_ne!(pricing_move, shop_move);
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

#[test]
fn addresses_normalise_to_64_lowercase_hex_digits() {
    let one = format!("{:0>64}", "1");
    assert_eq!(normalize_address("0x1"), one);
    assert_eq!(normalize_address("0X1"), one);
    assert_eq!(normalize_address("1"), one);
    assert_eq!(normalize_address("0xAbC"), format!("{:0>64}", "abc"));
    assert_eq!(normalize_address("0XABC"), format!("{:0>64}", "abc"));
}

#[test]
fn line_lengths_count_every_line_and_no_phantom_last_line() {
    assert_eq!(compute_line_lengths("ab\nc\n"), vec![2, 1]);
    assert_eq!(compute_line_lengths("ab\nc"), vec![2, 1]);
    assert_eq!(compute_line_lengths("ab\r\n\n"), vec![3, 0]);
    assert_eq!(compute_line_lengths(""), Vec::<u32>::new());
}

// ---------------------------------------------------------------------------
// Aptos disassembly
// ---------------------------------------------------------------------------

#[test]
fn a_blank_line_ends_a_disassembled_function_body() {
    let masm = "\
module 0x1::demo
// Function definition at index 0
public fun do_thing_2(l0: u64): u64
    copy_loc l0
    ret

struct Foo has drop
    x: u64
";
    let parsed = parse_aptos_disassembly(masm).unwrap();
    let f = &parsed.functions[&0];
    // Names keep their underscores and digits.
    assert_eq!(f.name, "do_thing_2");
    assert_eq!(f.pc_to_line(1), Some(5));
    assert_eq!(
        f.pc_to_line(2),
        None,
        "text after the blank line is no instruction"
    );
    assert_eq!(f.pc_to_line.len(), 2);
}

#[test]
fn a_column_points_at_the_mnemonic_unless_a_branch_label_precedes_it() {
    let masm = "\
module 0x1::demo
// Function definition at index 0
fun f(): vector<u8>
    ld_const<vector<u8>> b\"key: value\"
l3: ret
";
    let parsed = parse_aptos_disassembly(masm).unwrap();
    let f = &parsed.functions[&0];
    assert_eq!(f.pc_to_column(0), Some(5));
    assert_eq!(f.pc_to_column(1), Some(5));
}

#[test]
fn a_function_definition_without_a_header_is_refused() {
    let masm = "\
module 0x1::demo
// Function definition at index 0
// Function definition at index 1
fun g()
    ret
";
    let err = parse_aptos_disassembly(masm).unwrap_err();
    assert!(err.contains("no header"), "{err}");
}

// ---- BytecodeShape: when a local build is the bytecode that ran ----

mod bytecode_shape {
    use codetracer_move_recorder::move_debug_info::BytecodeShape;

    /// What `sui replay` wrote for a module published at a new address
    /// (`.mvb`), shortened from a real local-node replay.
    const CHAIN: &str = "\
// Move bytecode v7
module 664878b82d905bd151f13f7500434a624ff0d90e5e6289a38a9c28e01a362aa8.counter_demo {
use 0000000000000000000000000000000000000000000000000000000000000002::event;

struct Summed has copy, drop {
\ttotal: u64,
\tsteps: u64
}

add_up(Arg0: u64): u64 {
L1:\tloc0: u64
B0:
\t0: LdU64(0)
\t1: StLoc[1](loc0: u64)
\t2: CopyLoc[0](Arg0: u64)
\t3: Ret
}

entry public(package) run<Ty0: copy + drop>(Arg0: u64) {
B0:
\t0: CopyLoc[0](Arg0: u64)
\t1: Call add_up(u64): u64
\t2: Pop
\t3: Ret
}

native public emit<Ty0: copy + drop>(Arg0: Ty0);

Constants [
\t0 => u64: 7
]
}
";

    fn shape(text: &str) -> BytecodeShape {
        BytecodeShape::of_disassembly(text).expect("a module")
    }

    #[test]
    fn the_local_build_at_0x0_equals_the_published_module() {
        // The build names 0x0 in the module and use lines, and its locals
        // keep their source names: neither is the code.
        let local = CHAIN
            .replace(
                "module 664878b82d905bd151f13f7500434a624ff0d90e5e6289a38a9c28e01a362aa8.",
                "module 0.",
            )
            .replace(
                "use 0000000000000000000000000000000000000000000000000000000000000002::event;",
                "use 2::event;",
            )
            .replace("StLoc[1](loc0: u64)", "StLoc[1](sum#1#0: u64)")
            .replace("CopyLoc[0](Arg0: u64)", "CopyLoc[0](n#0#0: u64)");
        assert_ne!(local, CHAIN, "precondition: the texts differ");
        assert_eq!(shape(&local), shape(CHAIN));
    }

    #[test]
    fn the_function_table_is_read_from_every_kind_of_header() {
        assert_eq!(shape(CHAIN).functions, ["add_up", "run", "emit"]);
    }

    #[test]
    fn any_difference_in_code_or_declarations_is_another_module() {
        for (what, from, to) in [
            ("an instruction", "\t0: LdU64(0)", "\t0: LdU64(1)"),
            ("a constant", "\t0 => u64: 7", "\t0 => u64: 8"),
            (
                "a parameter type",
                "add_up(Arg0: u64): u64 {",
                "add_up(Arg0: bool): u64 {",
            ),
            (
                "a return type",
                "add_up(Arg0: u64): u64 {",
                "add_up(Arg0: u64): u128 {",
            ),
            ("a local's type", "L1:\tloc0: u64", "L1:\tloc0: u128"),
            ("a struct field", "\ttotal: u64,", "\ttotal: u128,"),
            ("a function's name", "add_up(Arg0", "add_down(Arg0"),
            ("a visibility", "entry public(package) run", "public run"),
            (
                "an ability",
                "struct Summed has copy, drop {",
                "struct Summed has drop {",
            ),
        ] {
            assert!(CHAIN.contains(from), "precondition for {what}");
            let other = CHAIN.replacen(from, to, 1);
            assert_ne!(
                shape(&other),
                shape(CHAIN),
                "{what} differs, so must the shape"
            );
        }
    }

    #[test]
    fn a_gap_in_instruction_positions_is_not_a_module() {
        let gap = CHAIN.replacen(
            "\t2: CopyLoc[0](Arg0: u64)",
            "\t5: CopyLoc[0](Arg0: u64)",
            1,
        );
        assert!(BytecodeShape::of_disassembly(&gap).is_none());
        // CONTROL: the text without the gap parses.
        assert!(BytecodeShape::of_disassembly(CHAIN).is_some());
    }

    #[test]
    fn text_without_a_module_is_refused() {
        assert!(BytecodeShape::of_disassembly("").is_none());
        assert!(BytecodeShape::of_disassembly("add_up(Arg0: u64): u64 {\n\t0: Ret\n}\n").is_none());
    }
}

// ---- --source-dir: code inlined from another file ----

mod inlined_code {
    use codetracer_move_recorder::move_debug_info::source_modules_from_dirs;
    use sha2::{Digest, Sha256};
    use std::fs;
    use std::path::Path;

    const OWN: &str =
        "module 0x0::m {\n    fun f(v: vector<u64>) {\n        v.do!(|x| g(x));\n    }\n}\n";
    const MACROS: &str = "module std::vector {\n    public macro fun do<$T>($v: vector<$T>, $f: |$T|) {\n        let mut v = $v;\n        while (!v.is_empty()) $f(v.pop_back());\n    }\n}\n";

    fn hash(text: &str) -> String {
        Sha256::digest(text.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// A package whose `f` has pc 0 in its own file (line 3) and pc 1
    /// inlined from the macro's body (line 4 of `vector.move`).
    fn package(root: &Path, keep_copy: bool) {
        let build = root.join("build/p");
        fs::create_dir_all(root.join("sources")).unwrap();
        fs::create_dir_all(build.join("debug_info")).unwrap();
        fs::create_dir_all(build.join("sources/dependencies/MoveStdlib")).unwrap();
        fs::write(root.join("sources/m.move"), OWN).unwrap();
        fs::write(build.join("sources/m.move"), OWN).unwrap();
        if keep_copy {
            fs::write(
                build.join("sources/dependencies/MoveStdlib/vector.move"),
                MACROS,
            )
            .unwrap();
        }
        let at = |text: &str, needle: &str| text.find(needle).unwrap();
        let own = hash(OWN);
        let other = hash(MACROS);
        let json = serde_json::json!({
            "from_file_path": root.join("sources/m.move"),
            "definition_location": {"file_hash": own, "start": 7, "end": 13},
            "module_name": ["0000000000000000000000000000000000000000000000000000000000000000", "m"],
            "function_map": {"0": {
                "definition_location": {"file_hash": own, "start": at(OWN, "f("), "end": at(OWN, "f(") + 1},
                "parameters": [["v#0#0", {"file_hash": own, "start": 0, "end": 1}]],
                "locals": [],
                "code_map": {
                    "0": {"file_hash": own, "start": at(OWN, "v.do!"), "end": at(OWN, "v.do!") + 5},
                    "1": {"file_hash": other, "start": at(MACROS, "while"), "end": at(MACROS, "while") + 5},
                }
            }}
        });
        fs::write(build.join("debug_info/m.json"), json.to_string()).unwrap();
    }

    #[test]
    fn an_inlined_position_names_its_own_file_and_line() {
        let dir = tempfile::tempdir().unwrap();
        package(dir.path(), true);
        let modules = source_modules_from_dirs(&[dir.path().to_path_buf()]);
        assert_eq!(modules.len(), 1);
        let m = &modules[0];
        assert_eq!(m.unplaced_positions, 0);
        let f = &m.info.functions[&0];
        assert_eq!(f.pc_to_line(0), Some(3));
        assert_eq!(f.pc_path(0), None, "pc 0 is in the module's own file");
        assert_eq!(
            f.pc_to_line(1),
            Some(4),
            "the macro body's line in its own file"
        );
        let path = f.pc_path(1).expect("pc 1 is in another file");
        assert!(
            path.ends_with("dependencies/MoveStdlib/vector.move"),
            "{path:?}"
        );
        assert!(m.info.other_sources.iter().any(|(p, _)| p == path));
    }

    #[test]
    fn an_inlined_position_whose_file_is_gone_is_counted_not_placed() {
        let dir = tempfile::tempdir().unwrap();
        package(dir.path(), false);
        let modules = source_modules_from_dirs(&[dir.path().to_path_buf()]);
        let m = &modules[0];
        assert_eq!(m.unplaced_positions, 1);
        let f = &m.info.functions[&0];
        // Not on line 4 of the module's own file, which is `}`.
        assert_eq!(f.pc_to_line(1), None);
        // CONTROL: the own-file position is still there.
        assert_eq!(f.pc_to_line(0), Some(3));
    }

    #[test]
    fn a_build_names_its_module_by_a_move_name() {
        let dir = tempfile::tempdir().unwrap();
        package(dir.path(), true);
        let json = dir.path().join("build/p/debug_info/m.json");
        let text = fs::read_to_string(&json).unwrap();
        fs::create_dir(dir.path().join("build/p/bytecode_modules")).unwrap();
        fs::write(dir.path().join("build/p/bytecode_modules/m.mv"), "own").unwrap();
        fs::write(dir.path().join("elsewhere.mv"), "another").unwrap();
        let found = |name: &str| {
            fs::write(&json, text.replace("\"m\"", &format!("\"{name}\""))).unwrap();
            source_modules_from_dirs(&[dir.path().to_path_buf()])
        };
        for name in ["../../../elsewhere", "a/m", "a:m", ""] {
            assert!(found(name).is_empty(), "{name}");
        }
        // CONTROL: the build as it was made.
        let bytecode = found("m")[0].bytecode.clone().unwrap();
        assert!(bytecode.ends_with("build/p/bytecode_modules/m.mv"));
    }
}
