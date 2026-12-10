//! The stock Aptos `MOVE_VM_TRACE` path: CSV parsing edge cases, and what
//! `convert_aptos_trace` writes, decoded with `ct-print`.

mod common;

use std::path::Path;
use std::process::Command;

use codetracer_move_recorder::aptos_adapter::{
    AptosEnrichedEntry, AptosTraceEntry, convert_aptos_trace, parse_move_vm_trace_csv,
};

#[test]
fn a_function_name_containing_commas_is_split_at_the_last_comma() {
    let entries = parse_move_vm_trace_csv("0x1::m::swap<u8, u64>,3\n");
    assert_eq!(
        entries,
        vec![AptosTraceEntry {
            function_name: "0x1::m::swap<u8, u64>".to_string(),
            pc: 3,
        }]
    );
}

#[test]
fn whitespace_around_the_csv_fields_is_trimmed() {
    let entries = parse_move_vm_trace_csv("  0x1::m::f , 4  \n");
    assert_eq!(
        entries,
        vec![AptosTraceEntry {
            function_name: "0x1::m::f".to_string(),
            pc: 4,
        }]
    );
}

fn entry(function: &str, pc: u64, gas: Option<(u64, u64)>) -> AptosEnrichedEntry {
    AptosEnrichedEntry {
        trace: AptosTraceEntry {
            function_name: function.to_string(),
            pc,
        },
        gas_cost: gas.map(|g| g.0),
        total_gas: gas.map(|g| g.1),
    }
}

/// Convert `entries` and return `ct-print --full` of the bundle.
fn converted(test_name: &str, entries: &[AptosEnrichedEntry]) -> serde_json::Value {
    let ct_print = common::prerequisites::require_ct_print(test_name);
    let tmp = tempfile::TempDir::new().unwrap();
    let out = tmp.path().join("ct-out");
    convert_aptos_trace(entries, Path::new("transfer.move"), &out).expect("conversion succeeds");
    let ct = std::fs::read_dir(&out)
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

fn events_of<'a>(doc: &'a serde_json::Value, kind: &str) -> Vec<&'a serde_json::Value> {
    doc["events"]
        .as_array()
        .expect("events array")
        .iter()
        .filter(|e| e["kind"] == kind)
        .collect()
}

#[test]
fn each_run_of_entries_in_one_function_is_one_call_with_one_step_per_entry() {
    let entries = [
        entry("0x1::coin::transfer", 0, Some((5, 42))),
        entry("0x1::coin::transfer", 1, Some((5, 42))),
        entry("0x1::coin::withdraw", 0, Some((7, 9))),
        entry("0x1::coin::deposit", 0, None),
    ];
    let doc = converted(
        "each_run_of_entries_in_one_function_is_one_call_with_one_step_per_entry",
        &entries,
    );

    // One call per run of entries, each a direct child of the toplevel:
    // a function's call returns before the next one opens.
    let calls: Vec<(String, i64)> = events_of(&doc, "call_entry")
        .iter()
        .map(|c| {
            (
                c["function"].as_str().unwrap().to_string(),
                c["depth"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        calls,
        vec![
            ("<toplevel>".to_string(), 0),
            ("0x1::coin::transfer".to_string(), 1),
            ("0x1::coin::withdraw".to_string(), 1),
            ("0x1::coin::deposit".to_string(), 1),
        ]
    );

    // The entry step, then one step per entry on placeholder lines 1..=N.
    let steps: Vec<(String, i64)> = events_of(&doc, "step")
        .iter()
        .map(|s| {
            (
                s["function"].as_str().unwrap().to_string(),
                s["line"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        steps,
        vec![
            ("<toplevel>".to_string(), 1),
            ("0x1::coin::transfer".to_string(), 1),
            ("0x1::coin::transfer".to_string(), 2),
            ("0x1::coin::withdraw".to_string(), 3),
            ("0x1::coin::deposit".to_string(), 4),
        ]
    );

    // Gas annotations are recorded once per call, on its first step.
    let gas: Vec<(String, String, i64)> = events_of(&doc, "step")
        .iter()
        .flat_map(|s| {
            let function = s["function"].as_str().unwrap().to_string();
            s["vars"]
                .as_array()
                .unwrap()
                .iter()
                .map(move |v| {
                    (
                        function.clone(),
                        v["varname"].as_str().unwrap().to_string(),
                        v["value"]["i"].as_i64().unwrap(),
                    )
                })
                .collect::<Vec<_>>()
        })
        .collect();
    let s = |f: &str, n: &str, i: i64| (f.to_string(), n.to_string(), i);
    assert_eq!(
        gas,
        vec![
            s("0x1::coin::transfer", "gas_cost", 5),
            s("0x1::coin::transfer", "total_gas", 42),
            s("0x1::coin::withdraw", "gas_cost", 7),
            s("0x1::coin::withdraw", "total_gas", 9),
        ]
    );
}
