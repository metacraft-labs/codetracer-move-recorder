//! CLI-surface integration tests for `codetracer-move-recorder`.
//!
//! Tests cover three areas:
//!
//! 1. **Smoke tests** — basic `--help`, `--version`, error paths.
//! 2. **`ct print` content** — record a fixture and pipe the resulting
//!    `.ct` container through `ct-print --json` from
//!    `codetracer-trace-format-nim` to make content-level assertions.
//!    `ct-print` is required: when it has not been built, that test
//!    fails with a message saying how to build it (see
//!    `tests/common/prerequisites.rs`).
//! 3. **CLI env-var contract** — exercise the post-2026-05-08
//!    `CODETRACER_MOVE_RECORDER_OUT_DIR` /
//!    `CODETRACER_MOVE_RECORDER_DISABLED` env vars and the
//!    no-`--format` invariant of the CodeTracer recorder CLI convention
//!    (recorders write CTFS only; env vars are fallbacks for CLI flags).
//!
//! History note: pre-2026-05-08 the recorder shipped a `--format
//! ctfs|binary|json` flag and the `record_creates_output_files` test
//! passed `--format ctfs` implicitly (it was the default).  When the
//! convention switched to CTFS-only the `--format` argument was
//! removed and the smoke test was rewritten to omit it, so a passing
//! smoke test now also shows that recording works with no format choice.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use common::prerequisites::require_ct_print;

/// CTFS magic bytes: C0 DE 72 AC E2.
const CTFS_MAGIC: [u8; 5] = [0xC0, 0xDE, 0x72, 0xAC, 0xE2];

fn cargo_bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_codetracer-move-recorder"))
}

/// Path to a real Sui move-trace-format v3 NDJSON fixture (zstd-compressed).
///
/// Captured from `sui move test --trace-execution` against the
/// `flow_test` Move package; small enough to keep in-tree and
/// representative enough to exercise the converter's full code path
/// (multiple frames, instructions, effects).
fn flow_test_trace_fixture() -> PathBuf {
    PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/test-programs/move/flow_test/traces/\
         flow_test__flow_test__test_computation.json.zst"
    ))
}

/// Path to the corresponding `.move` source file.
fn flow_test_source_path() -> PathBuf {
    PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/test-programs/move/flow_test/sources/flow_test.move"
    ))
}

// ===========================================================================
// Smoke tests
// ===========================================================================

#[test]
fn help_succeeds_and_mentions_name() {
    let output = cargo_bin().arg("--help").output().expect("failed to run");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("codetracer-move-recorder"),
        "Help output should mention codetracer-move-recorder, got: {stdout}"
    );
}

#[test]
fn version_succeeds_and_contains_version() {
    let output = cargo_bin()
        .arg("--version")
        .output()
        .expect("failed to run");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("0.1.0"),
        "Version output should contain 0.1.0, got: {stdout}"
    );
}

#[test]
fn record_nonexistent_file_fails() {
    let output = cargo_bin()
        .args(["record", "/nonexistent/path/trace.json.zst"])
        .output()
        .expect("failed to run");
    assert!(
        !output.status.success(),
        "record with nonexistent file should fail"
    );
}

#[test]
fn record_creates_output_files() {
    let tmp = tempfile::TempDir::new().expect("failed to create temp dir");

    // Write a minimal valid NDJSON trace file (not compressed, .json extension).
    let trace_file = tmp.path().join("dummy_trace.json");
    let trace_data = "{\"version\":3}\n{\"OpenFrame\":{\"frame\":{\"frame_id\":1,\"function_name\":\"main\",\"module\":{\"address\":\"0x0\",\"name\":\"test\"},\"type_instantiation\":[],\"parameters\":[],\"return_types\":[],\"locals_types\":[],\"is_native\":false},\"gas_left\":1000}}\n{\"CloseFrame\":{\"frame_id\":1,\"return_\":[],\"gas_left\":900}}\n";
    std::fs::write(&trace_file, trace_data).expect("failed to write dummy trace");

    let out_dir = tmp.path().join("ct-traces");

    let output = cargo_bin()
        .args([
            "record",
            "-o",
            out_dir.to_str().unwrap(),
            trace_file.to_str().unwrap(),
        ])
        .output()
        .expect("failed to run");

    assert!(
        output.status.success(),
        "record should succeed, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Verify .ct output with CTFS magic bytes.
    let ct_files: Vec<_> = std::fs::read_dir(&out_dir)
        .expect("read output dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "ct"))
        .collect();
    assert!(
        !ct_files.is_empty(),
        "expected at least one .ct file in output dir"
    );
    let content = std::fs::read(&ct_files[0]).expect("read .ct file");
    assert!(content.len() >= CTFS_MAGIC.len(), ".ct file too small");
    assert_eq!(
        &content[..CTFS_MAGIC.len()],
        &CTFS_MAGIC,
        "CTFS magic bytes mismatch"
    );
}

// ===========================================================================
// CTFS content via `ct-print` — replaces the legacy `--format json` content
// assertions
// ===========================================================================

/// Record the bundled `flow_test` Sui-format NDJSON fixture, then convert
/// the produced `.ct` container to JSON via `ct-print` and assert on:
///
/// 1. **Structural anchors** (legacy layer): `ct-print --json` output
///    contains the source filename and at least one Move function name
///    somewhere in the textual rendering.
/// 2. **Exact decoded values** (the layer enabled by `ct-print --full`):
///    the `flow_test::test_computation` Move function executes the let
///    bindings `a = 10`, `b = 32`, `sum_val = a + b = 42`,
///    `doubled = sum_val * 2 = 84`, `final_result = doubled + a = 94`.
///    The Move recorder surfaces locals via `Effect::Read`/`Effect::Write`
///    using source-level identifiers when the Sui Move compiler's
///    debug-info JSON sidecar at
///    `<package_root>/build/<PackageName>/debug_info/<Module>.json` is
///    available (see `crate::move_debug_info`); for hand-rolled NDJSON
///    fixtures without a `build/` directory the recorder falls back to
///    synthetic `local_<N>` slot names.  With debug-info source-line
///    stepping, VM stack temporaries (`stack_top` / `popped`) are
///    filtered and the source locals carry the values.  Each binding
///    must surface in the trace as a step variable with a decoded `Int`
///    ValueRecord whose `i` field matches the literal value from the
///    source program.
///
/// Pre-2026-05-08 the recorder shipped a `--format json` mode and a
/// trace.json file was written directly.  The convention now mandates
/// CTFS-only output; `ct print` is the canonical conversion tool.
/// `ct-print --full` (added 2026-05
/// in `codetracer-trace-format-nim`) is what enables the exact-value
/// layer — its output is a deterministic JSON document with every CBOR
/// `ValueRecord` decoded to a structured form like
/// `{"kind":"Int","i":42,"type_id":N}`.
///
/// The Move recorder's note about `Variable` integer payloads not
/// round-tripping through `ct-print --json` is empirically obsolete
/// for `--full`: the `register_variable_with_full_value` path decodes
/// back to `{"kind":"Int","i":<n>,"type_id":N}` with values intact.
/// Variables not directly representable as small ints (e.g. booleans
/// produced by comparison opcodes) surface as `{"kind":"Raw","r":"true"}`,
/// which is why the strict layer below filters to `Int` payloads
/// before doing arithmetic comparisons.
#[test]
fn test_recorded_trace_via_ct_print_json() {
    // The Move recorder is CTFS-only, so the content-level assertions below
    // are made on `ct-print`'s decoding of the recorded `.ct` container --
    // the workflow the recorder CLI conventions prescribe for downstream
    // tools and golden snapshots.  Without ct-print the test cannot check
    // anything, so it fails rather than passing.
    let ct_print = require_ct_print("test_recorded_trace_via_ct_print_json");

    // The fixture is checked in; its absence is a broken checkout, not a
    // missing optional tool.
    let trace_fixture = flow_test_trace_fixture();
    assert!(
        trace_fixture.is_file(),
        "checked-in flow_test trace fixture is missing at {}",
        trace_fixture.display()
    );

    let tmp = tempfile::tempdir().expect("failed to create temp dir");
    let out_dir = tmp.path().join("traces");

    // Drive the recorder through the binary entry point so the test
    // exercises the full CLI surface (and the new env-var contract).
    let output = cargo_bin()
        .args(["record"])
        .args(["--out-dir"])
        .arg(&out_dir)
        .args(["--source"])
        .arg(flow_test_source_path())
        .arg(&trace_fixture)
        .env_remove("CODETRACER_MOVE_RECORDER_DISABLED")
        .env_remove("CODETRACER_MOVE_RECORDER_OUT_DIR")
        .output()
        .expect("failed to run recorder");

    assert!(
        output.status.success(),
        "recorder should succeed on flow_test fixture; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let ct_files: Vec<_> = std::fs::read_dir(&out_dir)
        .expect("failed to read output directory")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "ct"))
        .collect();
    assert!(
        !ct_files.is_empty(),
        "expected at least one .ct file in {}",
        out_dir.display()
    );
    let ct_path = &ct_files[0];

    // -----------------------------------------------------------------
    // Layer 1 (legacy): ct-print --json — substring presence checks.
    // Kept as a safety net so a regression in the textual rendering
    // is caught even if --full's JSON shape evolves.
    // -----------------------------------------------------------------
    let output = Command::new(&ct_print)
        .args(["--json"])
        .arg(ct_path)
        .output()
        .expect("failed to run ct-print");

    assert!(
        output.status.success(),
        "ct-print --json should succeed; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout_json = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout_json.is_empty(),
        "ct-print --json produced empty output"
    );

    // Structural anchor 1: the fixture source path name appears in the
    // path stream rendered by ct-print.
    assert!(
        stdout_json.contains("flow_test.move"),
        "ct-print --json output should mention the fixture source path \
         (flow_test.move); got:\n{stdout_json}"
    );

    // Structural anchor 2: at least one of the Move function names from
    // the fixture's `flow_test` module should appear.  The fixture
    // captured `test_computation`; the converter also emits the
    // synthetic `<toplevel>` frame that wraps every recording.
    let fn_anchor = ["test_computation", "toplevel"]
        .iter()
        .any(|v| stdout_json.contains(v));
    assert!(
        fn_anchor,
        "ct-print --json output should mention at least one Move function \
         name (test_computation/toplevel); got:\n{stdout_json}"
    );

    // -----------------------------------------------------------------
    // Layer 2 (the upgrade): ct-print --full — exact decoded values.
    // -----------------------------------------------------------------
    let full_output = Command::new(&ct_print)
        .args(["--full", "--strip-paths"])
        .arg(ct_path)
        .output()
        .expect("failed to run ct-print --full");

    assert!(
        full_output.status.success(),
        "ct-print --full should succeed; stderr: {}",
        String::from_utf8_lossy(&full_output.stderr)
    );

    let doc: serde_json::Value = serde_json::from_slice(&full_output.stdout)
        .expect("ct-print --full should emit valid JSON");

    // ----- Function table: `test_computation` must appear -------------
    // The Move recorder currently registers function names as bare
    // identifiers (no module qualifier), but downstream tooling may add
    // one (e.g. `flow_test::flow_test::test_computation`), so we use
    // `ends_with` to stay robust against that.
    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        functions.iter().any(|f| f.ends_with("test_computation")),
        "expected `test_computation` in functions table; got {:?}",
        functions
    );

    // ----- Path table: the canonical fixture path must appear ---------
    let paths: Vec<&str> = doc["paths"]
        .as_array()
        .expect("paths array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        paths.iter().any(|p| p.ends_with("flow_test.move")),
        "expected flow_test.move in paths table; got {:?}",
        paths
    );

    // ----- Step / call counts ----------------------------------------
    // The Move converter wraps the bytecode trace in exactly one
    // `call_entry` for `test_computation`, and `start` opens the
    // `<toplevel>` frame that roots the call tree at depth 0
    // (trace-events.md, "Recorder Integration — Starting a Recording"),
    // so the recording holds two calls.  These are stable properties
    // of the canonical fixture — if they change, that's a real
    // regression to investigate, not a flake.
    let counts = &doc["counts"];
    assert_eq!(
        counts["calls"].as_u64(),
        Some(2),
        "expected 2 call events (<toplevel> + test_computation); counts={counts}",
    );

    let events = doc["events"].as_array().expect("events array");

    // ----- Call sequence: <toplevel> root, then test_computation ------
    let call_sequence: Vec<&str> = events
        .iter()
        .filter(|e| e["kind"] == "call_entry")
        .filter_map(|e| e["function"].as_str())
        .collect();
    assert_eq!(
        call_sequence.len(),
        2,
        "expected exactly 2 call_entry events; got {:?}",
        call_sequence
    );
    assert_eq!(
        call_sequence[0], "<toplevel>",
        "the call tree's root frame, opened by `start` at depth 0; got {:?}",
        call_sequence
    );
    assert!(
        call_sequence[1].ends_with("test_computation"),
        "expected the recorded call to be `test_computation`; got {:?}",
        call_sequence
    );

    // ----- Step lines: the body of `test_computation` -----------------
    // `record <trace-file>` must map bytecode PCs through the package
    // debug info, the same way `record <file.move>` does.  The fixture
    // body occupies lines 136–144 of `flow_test.move` (line 143 is a
    // comment).  A recording that never consults debug info collapses
    // to a single step on line 1.
    let step_lines: Vec<i64> = events
        .iter()
        .filter(|e| e["kind"] == "step")
        .filter_map(|e| e["line"].as_i64())
        .collect();
    let unique_step_lines: Vec<i64> = {
        let mut lines = step_lines.clone();
        lines.sort_unstable();
        lines.dedup();
        lines
    };
    assert_eq!(
        step_lines.len(),
        9,
        "expected 9 steps for test_computation; got lines {step_lines:?}"
    );
    assert_eq!(
        unique_step_lines,
        vec![136, 137, 138, 139, 140, 141, 142, 144],
        "steps must land on the real source lines of test_computation, not line 1; got {step_lines:?}"
    );
    assert!(
        events.iter().any(|e| {
            e["kind"] == "step"
                && e["function"]
                    .as_str()
                    .is_some_and(|f| f.ends_with("test_computation"))
        }),
        "expected at least one step inside `test_computation`; events={events:?}"
    );

    // ----- Exact decoded variable values ------------------------------
    // Collect every (varname, i64) pair surfaced by step events whose
    // value decoded as `Int`.  Move recorders also emit `Raw` payloads
    // for booleans (e.g. comparison opcodes preceding asserts); those
    // are ignored here because this fixture's checked values are all
    // u64-typed integer payloads.
    let observed_vars: Vec<(String, i64)> = events
        .iter()
        .filter(|e| e["kind"] == "step")
        .flat_map(|e| {
            e["vars"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
        })
        .filter_map(|v| {
            let name = v["varname"].as_str()?.to_string();
            let value = v.get("value")?.clone();
            let kind = value["kind"].as_str()?;
            // Only consume Int payloads.  Booleans/structs use other
            // ValueRecord variants and are not part of this fixture's
            // verified set.
            if kind != "Int" {
                return None;
            }
            let i = value["i"].as_i64()?;
            Some((name, i))
        })
        .collect();

    // The Move VM stores let-bindings in numbered local slots; the
    // recorder resolves those slots to source-level identifiers via
    // the package's compiler-emitted debug info JSON sidecar at
    // `<package_root>/build/<PackageName>/debug_info/<Module>.json`
    // (see `crate::move_debug_info`).  For `test_computation`'s body
    // the canonical assignments are (pinned by
    // `function_map["10"].locals == ["a#1#0", "doubled#1#0",
    // "sum_val#1#0"]` in `flow_test.json`, with the compiler-internal
    // `#scope#unique` suffix stripped):
    //   slot 0 (`a`)        = 10
    //   slot 1 (`doubled`)  = 84
    //   slot 2 (`sum_val`)  = 42
    // (`b = 32` is consumed before being stored back into a
    //  long-lived slot.  `final_result = 94` is computed and immediately
    //  fed into the assert.  Debug-info source-line stepping filters
    //  the VM `stack_top` / `popped` temporaries, so those two
    //  intermediates are not required here.)
    let expected_locals: &[(&str, i64)] = &[("a", 10), ("sum_val", 42), ("doubled", 84)];
    for (name, value) in expected_locals {
        assert!(
            observed_vars.iter().any(|(n, v)| n == name && v == value),
            "expected step variable `{name}` = {value} in --full output; \
             observed = {observed_vars:?}"
        );
    }
    assert!(
        observed_vars
            .iter()
            .all(|(n, _)| n != "stack_top" && n != "popped"),
        "debug-info source-line stepping filters VM stack temporaries; \
         observed = {observed_vars:?}"
    );
}

// ===========================================================================
// CLI env-var contract
// ===========================================================================

/// `CODETRACER_MOVE_RECORDER_OUT_DIR` must be honoured as a fallback
/// for `--out-dir`, and an explicit `--out-dir` must still win (the
/// CodeTracer recorder env-var convention).
#[test]
fn test_env_out_dir_used_when_flag_omitted() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let env_out_dir = tmp.path().join("via-env");

    // Use a minimal in-line trace; the Sui fixture path requires the
    // `--source` argument and we want to test the env-var path
    // independently of source-resolution behaviour.
    let trace_file = tmp.path().join("dummy_trace.json");
    let trace_data = "{\"version\":3}\n{\"OpenFrame\":{\"frame\":{\"frame_id\":1,\"function_name\":\"main\",\"module\":{\"address\":\"0x0\",\"name\":\"test\"},\"type_instantiation\":[],\"parameters\":[],\"return_types\":[],\"locals_types\":[],\"is_native\":false},\"gas_left\":1000}}\n{\"CloseFrame\":{\"frame_id\":1,\"return_\":[],\"gas_left\":900}}\n";
    std::fs::write(&trace_file, trace_data).expect("failed to write dummy trace");

    let output = cargo_bin()
        .args(["record"])
        .arg(&trace_file)
        .env("CODETRACER_MOVE_RECORDER_OUT_DIR", &env_out_dir)
        // Make sure the env-var doesn't bleed in from the developer's shell.
        .env_remove("CODETRACER_MOVE_RECORDER_DISABLED")
        .output()
        .expect("failed to run recorder");

    assert!(
        output.status.success(),
        "recorder should succeed when CODETRACER_MOVE_RECORDER_OUT_DIR is set; \
         stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // The env-var-supplied output dir must contain the .ct bundle.
    let ct_files: Vec<_> = std::fs::read_dir(&env_out_dir)
        .unwrap_or_else(|e| {
            panic!("expected env-supplied out-dir {env_out_dir:?} to exist after record: {e}")
        })
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "ct"))
        .collect();
    assert!(
        !ct_files.is_empty(),
        "expected the env-supplied output dir {env_out_dir:?} to receive the .ct trace bundle"
    );
}

/// `CODETRACER_MOVE_RECORDER_DISABLED=1` must skip recording entirely.
/// The recorder process should still exit 0 (the Move recorder doesn't
/// run a separate target subprocess — it consumes a recorded trace
/// file and converts it — so "disabled" simply means "don't write any
/// trace artefacts").
#[test]
fn test_env_disabled_skips_recording() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let out_dir = tmp.path().join("should-stay-empty");

    let trace_file = tmp.path().join("dummy_trace.json");
    let trace_data = "{\"version\":3}\n{\"OpenFrame\":{\"frame\":{\"frame_id\":1,\"function_name\":\"main\",\"module\":{\"address\":\"0x0\",\"name\":\"test\"},\"type_instantiation\":[],\"parameters\":[],\"return_types\":[],\"locals_types\":[],\"is_native\":false},\"gas_left\":1000}}\n{\"CloseFrame\":{\"frame_id\":1,\"return_\":[],\"gas_left\":900}}\n";
    std::fs::write(&trace_file, trace_data).expect("failed to write dummy trace");

    let output = cargo_bin()
        .args(["record"])
        .arg(&trace_file)
        .args(["--out-dir"])
        .arg(&out_dir)
        .env("CODETRACER_MOVE_RECORDER_DISABLED", "1")
        .output()
        .expect("failed to run recorder");

    assert!(
        output.status.success(),
        "recorder should succeed in disabled mode; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // No trace artefacts of any kind should have been written.
    let no_artefacts = !out_dir.exists()
        || (std::fs::read_dir(&out_dir)
            .map(|rd| rd.filter_map(|e| e.ok()).next().is_none())
            .unwrap_or(true));
    assert!(
        no_artefacts,
        "no trace artefacts should be written when \
         CODETRACER_MOVE_RECORDER_DISABLED=1; got files in {out_dir:?}"
    );
}

/// `--format` is no longer accepted at any level — clap must reject it.
/// The CodeTracer recorder CLI convention makes recorders CTFS-only.
#[test]
fn test_format_flag_rejected_by_clap() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let out_dir = tmp.path().join("traces");

    let trace_file = tmp.path().join("dummy_trace.json");
    let trace_data = "{\"version\":3}\n{\"OpenFrame\":{\"frame\":{\"frame_id\":1,\"function_name\":\"main\",\"module\":{\"address\":\"0x0\",\"name\":\"test\"},\"type_instantiation\":[],\"parameters\":[],\"return_types\":[],\"locals_types\":[],\"is_native\":false},\"gas_left\":1000}}\n{\"CloseFrame\":{\"frame_id\":1,\"return_\":[],\"gas_left\":900}}\n";
    std::fs::write(&trace_file, trace_data).expect("failed to write dummy trace");

    let output = cargo_bin()
        .args(["record"])
        .arg(&trace_file)
        .args(["--out-dir"])
        .arg(&out_dir)
        .args(["--format", "json"])
        .output()
        .expect("failed to run recorder");

    assert!(
        !output.status.success(),
        "--format should be rejected by clap; stdout: {}, stderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--format")
            || stderr.contains("unexpected argument")
            || stderr.contains("unrecognized")
            || stderr.contains("found argument"),
        "clap error should mention the unknown --format flag; got stderr:\n{stderr}"
    );
}

/// The CLI binary must not expose a `--format` flag at any level.
/// The CodeTracer recorder CLI convention makes recorders CTFS-only,
/// so there is no output format to choose.
#[test]
fn test_no_format_flag_in_help() {
    for subcmd in [None, Some("record"), Some("replay"), Some("aptos-replay")] {
        let mut cmd = cargo_bin();
        if let Some(s) = subcmd {
            cmd.arg(s);
        }
        cmd.arg("--help");

        let output = cmd.output().expect("failed to run --help");
        assert!(
            output.status.success(),
            "--help (subcmd={subcmd:?}) should exit 0"
        );

        let help = String::from_utf8_lossy(&output.stdout);
        assert!(
            !help.contains("--format"),
            "--help (subcmd={subcmd:?}) must not advertise --format; got:\n{help}"
        );
        assert!(
            !help.contains("CODETRACER_FORMAT"),
            "--help (subcmd={subcmd:?}) must not advertise CODETRACER_FORMAT; got:\n{help}"
        );
    }
}

/// `--help` must mention `ct print` so users know where to go for
/// human-readable conversion of the recorded CTFS bundle.
#[test]
fn test_help_mentions_ct_print() {
    let output = cargo_bin()
        .arg("--help")
        .output()
        .expect("failed to run --help");
    assert!(output.status.success(), "--help should exit 0");

    let help = String::from_utf8_lossy(&output.stdout);
    assert!(
        help.contains("ct print"),
        "--help must mention `ct print` as the conversion tool; got:\n{help}"
    );
}

// ===========================================================================
// `record` CLI: source lines, module selection, empty traces
// ===========================================================================

fn flow_test_package_dir() -> PathBuf {
    PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/test-programs/move/flow_test"
    ))
}

fn flow_test_abilities_trace_fixture() -> PathBuf {
    PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/test-programs/move/flow_test/traces/\
         flow_test__flow_test__test_abilities.json.zst"
    ))
}

fn find_ct_file(out_dir: &Path) -> PathBuf {
    std::fs::read_dir(out_dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", out_dir.display()))
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|ext| ext == "ct"))
        .unwrap_or_else(|| panic!("expected a .ct container in {}", out_dir.display()))
}

fn ct_print_full(test_name: &str, ct_path: &Path) -> serde_json::Value {
    let ct_print = require_ct_print(test_name);
    let output = Command::new(&ct_print)
        .args(["--full", "--strip-paths"])
        .arg(ct_path)
        .output()
        .expect("failed to run ct-print --full");
    assert!(
        output.status.success(),
        "ct-print --full should succeed; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("ct-print --full should emit valid JSON")
}

fn step_lines(doc: &serde_json::Value) -> Vec<i64> {
    doc["events"]
        .as_array()
        .expect("events array")
        .iter()
        .filter(|e| e["kind"] == "step")
        .filter_map(|e| e["line"].as_i64())
        .collect()
}

fn recorded_functions(doc: &serde_json::Value) -> Vec<String> {
    doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect()
}

/// Copy the checked-in `flow_test` package layout a `record <file.move>`
/// conversion needs (manifest, sources, debug info) into `dest`.
fn copy_flow_test_package_skeleton(dest: &Path) {
    let src = flow_test_package_dir();
    std::fs::create_dir_all(dest.join("sources")).unwrap();
    std::fs::create_dir_all(dest.join("build/flow_test/debug_info")).unwrap();
    std::fs::create_dir_all(dest.join("traces")).unwrap();
    std::fs::copy(src.join("Move.toml"), dest.join("Move.toml")).unwrap();
    std::fs::copy(
        src.join("sources/flow_test.move"),
        dest.join("sources/flow_test.move"),
    )
    .unwrap();
    std::fs::copy(
        src.join("sources/abilities_test.move"),
        dest.join("sources/abilities_test.move"),
    )
    .unwrap();
    std::fs::copy(
        src.join("build/flow_test/debug_info/flow_test.json"),
        dest.join("build/flow_test/debug_info/flow_test.json"),
    )
    .unwrap();
}

/// A Move CLI stand-in built by cargo: `record <file.move>` always runs
/// `<cli> move test --trace --path <pkg>`.  The tests plant the traces
/// themselves, so the stub only has to succeed and leave `traces/` alone.
/// A compiled binary runs on Windows; a `#!/bin/sh` file does not.
fn stub_move_cli() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_move-cli-stub"))
}

fn record_move_with_stub(
    package: &Path,
    source: &Path,
    out_dir: &Path,
    stub_cli: &Path,
) -> std::process::Output {
    cargo_bin()
        .args(["record", "--out-dir"])
        .arg(out_dir)
        .arg(source)
        .env("CODETRACER_MOVE_CLI", stub_cli)
        .env_remove("CODETRACER_MOVE_RECORDER_DISABLED")
        .env_remove("CODETRACER_MOVE_RECORDER_OUT_DIR")
        .current_dir(package)
        .output()
        .expect("failed to run recorder")
}

/// A finished Sui trace recorded with `--source` pointing at the module
/// must step on that module's real source lines and name the function
/// the trace actually ran.
#[test]
fn record_finished_trace_steps_on_source_lines_of_recorded_function() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let out_dir = tmp.path().join("traces");

    let output = cargo_bin()
        .args(["record", "--out-dir"])
        .arg(&out_dir)
        .args(["--source"])
        .arg(flow_test_source_path())
        .arg(flow_test_trace_fixture())
        .env_remove("CODETRACER_MOVE_RECORDER_DISABLED")
        .output()
        .expect("failed to run recorder");
    assert!(
        output.status.success(),
        "record of the finished computation trace should succeed; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let doc = ct_print_full(
        "record_finished_trace_steps_on_source_lines_of_recorded_function",
        &find_ct_file(&out_dir),
    );
    let functions = recorded_functions(&doc);
    assert!(
        functions.iter().any(|f| f.ends_with("test_computation")),
        "expected recorded function test_computation; got {functions:?}"
    );
    assert!(
        !functions.iter().any(|f| f.ends_with("test_abilities")),
        "finished computation trace must not record test_abilities; got {functions:?}"
    );

    let lines = step_lines(&doc);
    let mut unique = lines.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(
        lines.len(),
        9,
        "expected 9 steps on the computation body; got {lines:?}"
    );
    assert_eq!(
        unique,
        vec![136, 137, 138, 139, 140, 141, 142, 144],
        "steps must use debug-info source lines 136-144; got {lines:?}"
    );
}

/// Synthetic NDJSON with no package `build/` debug info must still
/// convert: the recorder falls back to line 1 rather than refusing.
#[test]
fn record_trace_without_debug_info_still_converts() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let trace_file = tmp.path().join("dummy_trace.json");
    let trace_data = "{\"version\":3}\n{\"OpenFrame\":{\"frame\":{\"frame_id\":1,\"function_name\":\"main\",\"module\":{\"address\":\"0x0\",\"name\":\"test\"},\"type_instantiation\":[],\"parameters\":[],\"return_types\":[],\"locals_types\":[],\"is_native\":false},\"gas_left\":1000}}\n{\"Instruction\":{\"type_parameters\":[],\"pc\":0,\"gas_left\":990,\"instruction\":\"LdU64(1)\"}}\n{\"CloseFrame\":{\"frame_id\":1,\"return_\":[],\"gas_left\":900}}\n";
    std::fs::write(&trace_file, trace_data).expect("write dummy trace");
    let out_dir = tmp.path().join("ct-traces");

    let output = cargo_bin()
        .args(["record", "--out-dir"])
        .arg(&out_dir)
        .arg(&trace_file)
        .output()
        .expect("failed to run recorder");
    assert!(
        output.status.success(),
        "a trace without debug info must still convert; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let doc = ct_print_full(
        "record_trace_without_debug_info_still_converts",
        &find_ct_file(&out_dir),
    );
    let functions = recorded_functions(&doc);
    assert!(
        functions.iter().any(|f| f.ends_with("main")),
        "expected recorded function main; got {functions:?}"
    );
    let lines = step_lines(&doc);
    assert!(
        !lines.is_empty(),
        "conversion without debug info must still emit steps; counts={}",
        doc["counts"]
    );
    assert!(
        lines.iter().all(|&line| line == 1),
        "without debug info every step stays on line 1; got {lines:?}"
    );
}

/// `--source` pointing at a path that is not the traced module's file
/// still converts.  Debug-info discovery walks up from `--source`; a
/// path outside any package `build/` tree cannot resolve PCs, so steps
/// stay on line 1 and the recording is named after the given path.
#[test]
fn record_source_path_that_does_not_fit_the_trace_still_converts() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let unrelated = tmp.path().join("unrelated.move");
    std::fs::write(&unrelated, "module other::unrelated {}\n").unwrap();
    let out_dir = tmp.path().join("ct-traces");

    let output = cargo_bin()
        .args(["record", "--out-dir"])
        .arg(&out_dir)
        .args(["--source"])
        .arg(&unrelated)
        .arg(flow_test_trace_fixture())
        .output()
        .expect("failed to run recorder");
    assert!(
        output.status.success(),
        "--source that does not fit the trace must still convert; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let doc = ct_print_full(
        "record_source_path_that_does_not_fit_the_trace_still_converts",
        &find_ct_file(&out_dir),
    );
    let functions = recorded_functions(&doc);
    assert!(
        functions.iter().any(|f| f.ends_with("test_computation")),
        "the trace still records test_computation; got {functions:?}"
    );
    let paths: Vec<&str> = doc["paths"]
        .as_array()
        .expect("paths array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        paths.iter().any(|p| p.ends_with("unrelated.move")),
        "the recording is anchored on the --source path; got {paths:?}"
    );
    let lines = step_lines(&doc);
    assert!(
        !lines.is_empty(),
        "conversion with a misfit --source must still emit steps"
    );
    assert!(
        lines.iter().all(|&line| line == 1),
        "a --source path outside the traced package cannot resolve debug-info lines; got {lines:?}"
    );
}

/// `--source` naming a different module in the same package still
/// finds that package's `build/` debug info, so PCs resolve to the
/// traced module's real source lines even though the recording's
/// primary path is the `--source` file.
#[test]
fn record_source_of_another_module_in_the_same_package_still_maps_lines() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let out_dir = tmp.path().join("ct-traces");
    let other_module = flow_test_package_dir().join("sources/abilities_test.move");

    let output = cargo_bin()
        .args(["record", "--out-dir"])
        .arg(&out_dir)
        .args(["--source"])
        .arg(&other_module)
        .arg(flow_test_trace_fixture())
        .output()
        .expect("failed to run recorder");
    assert!(
        output.status.success(),
        "--source of another module in the same package must still convert; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let doc = ct_print_full(
        "record_source_of_another_module_in_the_same_package_still_maps_lines",
        &find_ct_file(&out_dir),
    );
    let functions = recorded_functions(&doc);
    assert!(
        functions.iter().any(|f| f.ends_with("test_computation")),
        "the trace still records test_computation; got {functions:?}"
    );
    let lines = step_lines(&doc);
    let mut unique = lines.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(
        unique,
        vec![136, 137, 138, 139, 140, 141, 142, 144],
        "package debug info still maps the computation trace; got {lines:?}"
    );
}

/// A trace that is only the `{"version":3}` header has no execution.
/// `replay` refuses that input with `NO-TRACE-EVENTS`; `record` must
/// give the same refusal and write no recording.
#[test]
fn record_header_only_trace_is_refused_with_no_trace_events() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let trace_file = tmp.path().join("header_only.json");
    std::fs::write(&trace_file, "{\"version\":3}\n").unwrap();
    let out_dir = tmp.path().join("ct-traces");

    let output = cargo_bin()
        .args(["record", "--out-dir"])
        .arg(&out_dir)
        .arg(&trace_file)
        .output()
        .expect("failed to run recorder");
    assert!(
        !output.status.success(),
        "header-only trace must be refused; stdout: {}, stderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("NO-TRACE-EVENTS"),
        "refusal must carry the same NO-TRACE-EVENTS token as replay; stderr:\n{stderr}"
    );
    let wrote_ct = out_dir.exists()
        && std::fs::read_dir(&out_dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .any(|e| e.path().extension().is_some_and(|ext| ext == "ct"))
            })
            .unwrap_or(false);
    assert!(
        !wrote_ct,
        "a refused header-only trace must not leave a .ct recording"
    );
}

/// `record <file.move>` must pick the trace whose module component
/// equals the source stem.  Filenames are `<pkg>__<module>__<test>`,
/// so a substring match on the package/module name `flow_test` also
/// hits `flow_test__abilities_test__…` and records the wrong module.
#[test]
fn record_move_selects_trace_whose_module_matches_the_source() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let package = tmp.path().join("pkg");
    copy_flow_test_package_skeleton(&package);
    // Decoy first in lexicographic order: its name CONTAINS `flow_test`
    // (the package) while its module is `abilities_test`.
    std::fs::copy(
        flow_test_abilities_trace_fixture(),
        package.join("traces/flow_test__abilities_test__test_abilities.json.zst"),
    )
    .unwrap();
    std::fs::copy(
        flow_test_trace_fixture(),
        package.join("traces/flow_test__flow_test__test_computation.json.zst"),
    )
    .unwrap();
    let stub = stub_move_cli();
    let out_dir = tmp.path().join("ct-traces");

    let output = record_move_with_stub(
        &package,
        &package.join("sources/flow_test.move"),
        &out_dir,
        &stub,
    );
    assert!(
        output.status.success(),
        "record flow_test.move should succeed when exactly one trace matches that module; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let doc = ct_print_full(
        "record_move_selects_trace_whose_module_matches_the_source",
        &find_ct_file(&out_dir),
    );
    let functions = recorded_functions(&doc);
    assert!(
        functions.iter().any(|f| f.ends_with("test_computation")),
        "recording flow_test.move must run test_computation, not another module's test; got {functions:?}"
    );
    assert!(
        !functions.iter().any(|f| f.ends_with("test_abilities")),
        "must not record the abilities_test module's trace; got {functions:?}"
    );
    let lines = step_lines(&doc);
    let mut unique = lines.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(
        unique,
        vec![136, 137, 138, 139, 140, 141, 142, 144],
        "selected computation trace must step on lines 136-144; got {lines:?}"
    );
}

/// Aptos / Move-CLI traces are named `<address>__<module>__<test>`.
/// The module component is still the second `__` field and must match
/// the source stem exactly.
#[test]
fn record_move_selects_aptos_named_trace_by_exact_module() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let package = tmp.path().join("pkg");
    copy_flow_test_package_skeleton(&package);
    // Decoy sorts first and CONTAINS `flow_test` in the test name, while
    // its module component is `aaa`.  A substring match records it.
    std::fs::copy(
        flow_test_abilities_trace_fixture(),
        package.join("traces/0xabc__aaa__flow_test.json.zst"),
    )
    .unwrap();
    std::fs::copy(
        flow_test_trace_fixture(),
        package.join("traces/0xabc__flow_test__test_computation.json.zst"),
    )
    .unwrap();
    let stub = stub_move_cli();
    let out_dir = tmp.path().join("ct-traces");

    let output = record_move_with_stub(
        &package,
        &package.join("sources/flow_test.move"),
        &out_dir,
        &stub,
    );
    assert!(
        output.status.success(),
        "record flow_test.move should accept Aptos-style trace names; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let doc = ct_print_full(
        "record_move_selects_aptos_named_trace_by_exact_module",
        &find_ct_file(&out_dir),
    );
    let functions = recorded_functions(&doc);
    assert!(
        functions.iter().any(|f| f.ends_with("test_computation")),
        "Aptos-named traces must select module flow_test; got {functions:?}"
    );
    assert!(
        !functions.iter().any(|f| f.ends_with("test_abilities")),
        "must not record 0xabc__aaa__flow_test when flow_test.move was asked for; got {functions:?}"
    );
    let lines = step_lines(&doc);
    assert!(
        lines.iter().any(|&line| (136..=144).contains(&line)),
        "Aptos-named computation trace must step on the real source lines; got {lines:?}"
    );
}

/// Asking for `abilities_test.move` must not pick a `flow_test` trace
/// just because both names share a package prefix.
#[test]
fn record_move_selects_abilities_module_rather_than_package_name_substring() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let package = tmp.path().join("pkg");
    copy_flow_test_package_skeleton(&package);
    std::fs::copy(
        flow_test_trace_fixture(),
        package.join("traces/flow_test__flow_test__test_computation.json.zst"),
    )
    .unwrap();
    std::fs::copy(
        flow_test_abilities_trace_fixture(),
        package.join("traces/flow_test__abilities_test__test_abilities.json.zst"),
    )
    .unwrap();
    let stub = stub_move_cli();
    let out_dir = tmp.path().join("ct-traces");

    let output = record_move_with_stub(
        &package,
        &package.join("sources/abilities_test.move"),
        &out_dir,
        &stub,
    );
    assert!(
        output.status.success(),
        "record abilities_test.move should succeed; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let doc = ct_print_full(
        "record_move_selects_abilities_module_rather_than_package_name_substring",
        &find_ct_file(&out_dir),
    );
    let functions = recorded_functions(&doc);
    assert!(
        functions.iter().any(|f| f.ends_with("test_abilities")),
        "recording abilities_test.move must run test_abilities; got {functions:?}"
    );
    assert!(
        !functions.iter().any(|f| f.ends_with("test_computation")),
        "must not record the flow_test module when abilities_test.move was asked for; got {functions:?}"
    );
}

/// When several tests of the requested module remain, `record` cannot
/// guess which one the caller meant.  The repository documents no
/// other rule, so the command fails and lists the matching traces.
#[test]
fn record_move_several_tests_of_module_lists_them() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let package = tmp.path().join("pkg");
    copy_flow_test_package_skeleton(&package);
    std::fs::copy(
        flow_test_trace_fixture(),
        package.join("traces/flow_test__flow_test__test_computation.json.zst"),
    )
    .unwrap();
    std::fs::copy(
        flow_test_abilities_trace_fixture(),
        package.join("traces/flow_test__flow_test__test_abilities.json.zst"),
    )
    .unwrap();
    let stub = stub_move_cli();
    let out_dir = tmp.path().join("ct-traces");

    let output = record_move_with_stub(
        &package,
        &package.join("sources/flow_test.move"),
        &out_dir,
        &stub,
    );
    assert!(
        !output.status.success(),
        "several tests of the same module must be refused; stdout: {}, stderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("flow_test__flow_test__test_computation.json.zst"),
        "error must list the computation trace; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("flow_test__flow_test__test_abilities.json.zst"),
        "error must list the abilities trace of the same module; stderr:\n{stderr}"
    );
}

fn int_stack_values(doc: &serde_json::Value) -> Vec<i64> {
    doc["events"]
        .as_array()
        .expect("events array")
        .iter()
        .filter(|e| e["kind"] == "step")
        .flat_map(|e| e["vars"].as_array().cloned().unwrap_or_default())
        .filter_map(|v| {
            let name = v["varname"].as_str()?;
            if name != "stack_top" && name != "popped" {
                return None;
            }
            let value = v.get("value")?;
            if value["kind"].as_str()? != "Int" {
                return None;
            }
            value["i"].as_i64()
        })
        .collect()
}

/// A ready-made computation trace recorded with no package debug info
/// must keep the stack values 32 and 94.  The derived `--source` path
/// ends in `.move`, but no line is mapped, so the VM stack filter must
/// stay off.
#[test]
fn record_ready_made_trace_without_debug_info_keeps_stack_values() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let trace_copy = tmp
        .path()
        .join("flow_test__flow_test__test_computation.json.zst");
    std::fs::copy(flow_test_trace_fixture(), &trace_copy).expect("copy computation fixture");
    let out_dir = tmp.path().join("ct-traces");

    let output = cargo_bin()
        .args(["record", "--out-dir"])
        .arg(&out_dir)
        .arg(&trace_copy)
        .env_remove("CODETRACER_MOVE_RECORDER_DISABLED")
        .output()
        .expect("failed to run recorder");
    assert!(
        output.status.success(),
        "recording a ready-made trace without debug info must succeed; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let ct_path = find_ct_file(&out_dir);
    let doc = ct_print_full(
        "record_ready_made_trace_without_debug_info_keeps_stack_values",
        &ct_path,
    );
    let functions = recorded_functions(&doc);
    assert!(
        functions.iter().any(|f| f.ends_with("test_computation")),
        "the recording must contain test_computation; got {functions:?}"
    );
    let lines = step_lines(&doc);
    assert!(
        !lines.is_empty(),
        "conversion without debug info must still emit steps"
    );
    assert!(
        lines.iter().all(|&line| line == 1),
        "without debug info every step stays on line 1; got {lines:?}"
    );
    let stack_values = int_stack_values(&doc);
    for expected in [32_i64, 94] {
        assert!(
            stack_values.contains(&expected),
            "value {expected} must remain as a stack event when no line is mapped; \
             observed stack values = {stack_values:?}"
        );
    }
}

/// `sources/demo.move` declaring `module p::math` must select
/// `p__math__smoke.json.zst`.  The file stem `demo` is not the module.
#[test]
fn record_move_uses_module_declaration_when_file_stem_differs() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let package = tmp.path().join("pkg");
    std::fs::create_dir_all(package.join("sources")).unwrap();
    std::fs::create_dir_all(package.join("traces")).unwrap();
    std::fs::write(
        package.join("Move.toml"),
        "[package]\nname = \"p\"\nedition = \"2024.beta\"\n[dependencies]\n",
    )
    .unwrap();
    std::fs::write(
        package.join("sources/demo.move"),
        "module p::math {\n    #[test]\n    fun smoke() {}\n}\n",
    )
    .unwrap();
    // A second trace so the single-trace fallback cannot hide a stem match.
    std::fs::copy(
        flow_test_abilities_trace_fixture(),
        package.join("traces/p__other__decoy.json.zst"),
    )
    .unwrap();
    std::fs::copy(
        flow_test_trace_fixture(),
        package.join("traces/p__math__smoke.json.zst"),
    )
    .unwrap();
    let stub = stub_move_cli();
    let out_dir = tmp.path().join("ct-traces");

    let output = record_move_with_stub(
        &package,
        &package.join("sources/demo.move"),
        &out_dir,
        &stub,
    );
    assert!(
        output.status.success(),
        "record demo.move must select the math module trace; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let doc = ct_print_full(
        "record_move_uses_module_declaration_when_file_stem_differs",
        &find_ct_file(&out_dir),
    );
    let functions = recorded_functions(&doc);
    assert!(
        functions.iter().any(|f| f.ends_with("test_computation")),
        "the math-module trace must be the one recorded; got {functions:?}"
    );
    assert!(
        !functions.iter().any(|f| f.ends_with("test_abilities")),
        "must not record the decoy trace; got {functions:?}"
    );
}

/// `module a::b;` is a declaration too, and `module` text in comments
/// or strings is not.
#[test]
fn record_move_reads_semicolon_module_and_ignores_comments_and_strings() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let package = tmp.path().join("pkg");
    std::fs::create_dir_all(package.join("sources")).unwrap();
    std::fs::create_dir_all(package.join("traces")).unwrap();
    std::fs::write(
        package.join("Move.toml"),
        "[package]\nname = \"p\"\nedition = \"2024.beta\"\n[dependencies]\n",
    )
    .unwrap();
    std::fs::write(
        package.join("sources/demo.move"),
        "// module p::commented {\n\
         /* module p::blocked { */\n\
         module p::math;\n\
         fun unused() {\n\
             let _ = b\"module p::bytes\";\n\
             let _ = x\"6d6f64756c65\";\n\
             let _ = \"module p::quoted\";\n\
         }\n",
    )
    .unwrap();
    // A second trace so the single-trace fallback cannot hide a bad parse.
    std::fs::copy(
        flow_test_abilities_trace_fixture(),
        package.join("traces/p__other__decoy.json.zst"),
    )
    .unwrap();
    std::fs::copy(
        flow_test_trace_fixture(),
        package.join("traces/p__math__smoke.json.zst"),
    )
    .unwrap();
    let stub = stub_move_cli();
    let out_dir = tmp.path().join("ct-traces");

    let output = record_move_with_stub(
        &package,
        &package.join("sources/demo.move"),
        &out_dir,
        &stub,
    );
    assert!(
        output.status.success(),
        "semicolon module declaration must select p__math__smoke; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let doc = ct_print_full(
        "record_move_reads_semicolon_module_and_ignores_comments_and_strings",
        &find_ct_file(&out_dir),
    );
    let functions = recorded_functions(&doc);
    assert!(
        functions.iter().any(|f| f.ends_with("test_computation")),
        "must record the math module trace, not the decoy; got {functions:?}"
    );
    assert!(
        !functions.iter().any(|f| f.ends_with("test_abilities")),
        "must not record the decoy trace; got {functions:?}"
    );
}

/// When the source declares no module, names come from the compiler's
/// `build/<pkg>/debug_info/<Module>.json` files.
#[test]
fn record_move_uses_compiler_debug_info_module_names() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let package = tmp.path().join("pkg");
    copy_flow_test_package_skeleton(&package);
    std::fs::write(
        package.join("sources/demo.move"),
        "// no module declaration in this file\n",
    )
    .unwrap();
    std::fs::copy(
        flow_test_abilities_trace_fixture(),
        package.join("traces/flow_test__abilities_test__test_abilities.json.zst"),
    )
    .unwrap();
    std::fs::copy(
        flow_test_trace_fixture(),
        package.join("traces/flow_test__flow_test__test_computation.json.zst"),
    )
    .unwrap();
    let stub = stub_move_cli();
    let out_dir = tmp.path().join("ct-traces");

    let output = record_move_with_stub(
        &package,
        &package.join("sources/demo.move"),
        &out_dir,
        &stub,
    );
    assert!(
        output.status.success(),
        "compiler debug info must name module flow_test; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let doc = ct_print_full(
        "record_move_uses_compiler_debug_info_module_names",
        &find_ct_file(&out_dir),
    );
    let functions = recorded_functions(&doc);
    assert!(
        functions.iter().any(|f| f.ends_with("test_computation")),
        "compiler module flow_test must select the computation trace; got {functions:?}"
    );
    assert!(
        !functions.iter().any(|f| f.ends_with("test_abilities")),
        "must not record the abilities_test decoy; got {functions:?}"
    );
}

/// If only one trace exists, use it even when the file stem is not the
/// module name.
#[test]
fn record_move_uses_the_only_trace_when_stem_differs() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let package = tmp.path().join("pkg");
    std::fs::create_dir_all(package.join("sources")).unwrap();
    std::fs::create_dir_all(package.join("traces")).unwrap();
    std::fs::write(
        package.join("Move.toml"),
        "[package]\nname = \"p\"\nedition = \"2024.beta\"\n[dependencies]\n",
    )
    .unwrap();
    std::fs::write(
        package.join("sources/demo.move"),
        "module p::math {\n    #[test]\n    fun smoke() {}\n}\n",
    )
    .unwrap();
    std::fs::copy(
        flow_test_trace_fixture(),
        package.join("traces/p__math__smoke.json.zst"),
    )
    .unwrap();
    let stub = stub_move_cli();
    let out_dir = tmp.path().join("ct-traces");

    let output = record_move_with_stub(
        &package,
        &package.join("sources/demo.move"),
        &out_dir,
        &stub,
    );
    assert!(
        output.status.success(),
        "the only trace must be recorded; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let doc = ct_print_full(
        "record_move_uses_the_only_trace_when_stem_differs",
        &find_ct_file(&out_dir),
    );
    let functions = recorded_functions(&doc);
    assert!(
        functions.iter().any(|f| f.ends_with("test_computation")),
        "the only trace must be the one recorded; got {functions:?}"
    );
}
