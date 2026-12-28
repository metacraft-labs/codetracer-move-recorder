//! Tests for the replay pipeline and source lookup modules.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use codetracer_move_recorder::replay::{self, ReplayConfig};
use codetracer_move_recorder::source_lookup::SourceLookup;

/// Minimal valid NDJSON trace data for testing (Sui ≥1.68 format).
fn minimal_trace_ndjson() -> &'static str {
    concat!(
        r#"{"version":3}"#,
        "\n",
        r#"{"OpenFrame":{"frame":{"frame_id":1,"function_name":"transfer","module":{"address":"0x2","name":"coin"},"type_instantiation":[],"parameters":[],"return_types":[],"locals_types":[{"type_":"u64","ref_type":null}],"is_native":false},"gas_left":1000000}}"#,
        "\n",
        r#"{"Instruction":{"type_parameters":[],"pc":0,"gas_left":999990,"instruction":"LdU64(100)"}}"#,
        "\n",
        r#"{"Effect":{"Push":{"RuntimeValue":{"value":{"type":"U64","value":100}}}}}"#,
        "\n",
        r#"{"Effect":{"Write":{"location":{"Local":[1,0]},"root_value_after_write":{"RuntimeValue":{"value":{"type":"U64","value":100}}}}}}"#,
        "\n",
        r#"{"CloseFrame":{"frame_id":1,"return_":[{"RuntimeValue":{"value":{"type":"U64","value":100}}}],"gas_left":999900}}"#,
        "\n",
    )
}

// ---- find_trace_file tests ----

#[test]
fn test_find_trace_file_zst() {
    let tmp = tempfile::TempDir::new().unwrap();
    let zst_path = tmp.path().join("trace.json.zst");
    fs::write(&zst_path, b"fake zst data").unwrap();

    let found = replay::find_trace_file(tmp.path()).unwrap();
    assert_eq!(found, zst_path);
}

#[test]
fn test_find_trace_file_json() {
    let tmp = tempfile::TempDir::new().unwrap();
    let json_path = tmp.path().join("trace.json");
    fs::write(&json_path, b"fake json data").unwrap();

    let found = replay::find_trace_file(tmp.path()).unwrap();
    assert_eq!(found, json_path);
}

#[test]
fn test_find_trace_file_missing() {
    let tmp = tempfile::TempDir::new().unwrap();
    let result = replay::find_trace_file(tmp.path());
    assert!(result.is_err(), "should error when no trace file exists");
    let err_msg = result.unwrap_err().to_string();
    assert!(
        err_msg.contains("No trace file"),
        "error should mention missing trace file, got: {err_msg}"
    );
}

// ---- source lookup tests ----

#[test]
fn test_source_lookup_finds_move_file() {
    let tmp = tempfile::TempDir::new().unwrap();
    let sources_dir = tmp.path().join("sources");
    fs::create_dir_all(&sources_dir).unwrap();

    let move_file = sources_dir.join("coin.move");
    fs::write(&move_file, "module 0x2::coin {}").unwrap();

    let lookup = SourceLookup::new(vec![tmp.path().to_path_buf()]);
    let resolved = lookup.resolve("coin");
    assert!(resolved.is_some(), "should find coin.move");
    assert_eq!(resolved.unwrap(), move_file);
}

#[test]
fn test_source_lookup_nested_dirs() {
    let tmp = tempfile::TempDir::new().unwrap();
    let nested = tmp.path().join("project").join("sources");
    fs::create_dir_all(&nested).unwrap();

    let move_file = nested.join("token.move");
    fs::write(&move_file, "module 0x1::token {}").unwrap();

    let lookup = SourceLookup::new(vec![tmp.path().to_path_buf()]);
    let resolved = lookup.resolve("token");
    assert!(
        resolved.is_some(),
        "should find token.move in nested sources/"
    );
    assert_eq!(resolved.unwrap(), move_file);
}

#[test]
fn test_source_lookup_missing() {
    let tmp = tempfile::TempDir::new().unwrap();
    let lookup = SourceLookup::new(vec![tmp.path().to_path_buf()]);
    let resolved = lookup.resolve("nonexistent_module");
    assert!(
        resolved.is_none(),
        "should return None for missing module (not an error)"
    );
}

// ---- ReplayConfig tests ----

#[test]
fn test_replay_config_defaults() {
    let config = ReplayConfig::new("ABC123".to_string());
    assert_eq!(config.node, "mainnet");
    assert!(config.replay_dir.is_none());
    assert_eq!(config.digest, "ABC123");
    assert!(config.source_dir.is_none());
    assert_eq!(config.out_dir, PathBuf::from("./ct-traces/"));
}

// ---- end-to-end test (bypassing sui CLI) ----

#[test]
fn test_replay_end_to_end_with_existing_trace() {
    let tmp = tempfile::TempDir::new().unwrap();

    // Create a compressed trace file (.json.zst).
    let trace_data = minimal_trace_ndjson();
    let zst_path = tmp.path().join("trace.json.zst");
    let mut encoder = zstd::Encoder::new(
        fs::File::create(&zst_path).unwrap(),
        3, // compression level
    )
    .unwrap();
    encoder.write_all(trace_data.as_bytes()).unwrap();
    encoder.finish().unwrap();

    // Create a source directory with a .move file.
    let source_dir = tmp.path().join("sources");
    fs::create_dir_all(&source_dir).unwrap();
    fs::write(source_dir.join("coin.move"), "module 0x2::coin {}").unwrap();

    // Output directory.
    let out_dir = tmp.path().join("ct-traces");

    // Run the pipeline (skipping sui CLI).
    replay::replay_from_existing_trace(&zst_path, &[tmp.path().to_path_buf()], &out_dir)
        .expect("replay_from_existing_trace should succeed");

    // Verify .ct output with CTFS magic bytes.
    let ct_files: Vec<_> = std::fs::read_dir(&out_dir)
        .expect("read output dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().map_or(false, |ext| ext == "ct"))
        .collect();
    assert!(
        !ct_files.is_empty(),
        "expected at least one .ct file in output dir"
    );
    let content = std::fs::read(&ct_files[0]).expect("read .ct file");
    assert!(content.len() >= 5, ".ct file too small");
    assert_eq!(
        &content[..5],
        &[0xC0, 0xDE, 0x72, 0xAC, 0xE2],
        "CTFS magic bytes mismatch"
    );
}

// ---- `replay --source-dir` shares the checks of the disassembly path ----
//
// MOCK JUSTIFICATION: `sui` is replaced by a small shell script first on
// `PATH`. The real CLI replays a transaction fetched from a live GraphQL
// node, which a test cannot depend on. The script reproduces only the part
// of the CLI contract the recorder relies on — `--version` succeeds, and
// `replay` writes a trace at `<OUT>/<DIGEST>/trace.json.zst` — and what it
// writes is a committed `sui move test --trace` fixture. Everything the
// recorder does with that output runs unmocked.

#[cfg(unix)]
mod source_dir_cli {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Output};

    const DIGEST: &str = "SourceDirReplayDigest";
    const RECORDING_ID: &str = "019a4b9e-8d00-7abc-8def-0123456789ab";

    fn manifest_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
    }

    fn flow_test_package() -> PathBuf {
        manifest_dir().join("test-programs/move/flow_test")
    }

    fn computation_trace() -> PathBuf {
        flow_test_package().join("traces/flow_test__flow_test__test_computation.json.zst")
    }

    fn write_script(dir: &Path, name: &str, body: &str) {
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\nset -e\n{body}")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    struct Sandbox {
        _root: tempfile::TempDir,
        bin: PathBuf,
        out: PathBuf,
    }

    impl Sandbox {
        fn new() -> Self {
            let root = tempfile::TempDir::new().unwrap();
            let bin = root.path().join("bin");
            let out = root.path().join("out");
            fs::create_dir_all(&bin).unwrap();
            Sandbox {
                _root: root,
                bin,
                out,
            }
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

    fn fake_sui_writes(sandbox: &Sandbox, trace: &Path) {
        write_script(
            &sandbox.bin,
            "sui",
            &format!(
                "case \"$1\" in\n\
                 --version) echo 'sui 0.0.0-test'; exit 0 ;;\n\
                 replay)\n\
                   out=.; digest=\n\
                   while [ $# -gt 0 ]; do\n\
                     case \"$1\" in -o) out=\"$2\"; shift ;; --digest) digest=\"$2\"; shift ;; esac\n\
                     shift\n\
                   done\n\
                   mkdir -p \"$out/$digest\"\n\
                   cp '{}' \"$out/$digest/trace.json.zst\"\n\
                   exit 0 ;;\n\
                 esac\nexit 2\n",
                trace.display()
            ),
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

    fn positions(ct: &Path) -> serde_json::Value {
        codetracer_move_recorder::positions::container_positions(ct)
            .expect("positions reads the bundle")
    }

    fn function_names(doc: &serde_json::Value) -> Vec<String> {
        doc["calls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["function"].as_str().unwrap().to_string())
            .collect()
    }

    fn recording_holds_id(ct: &Path, id: &str) -> bool {
        fs::read(ct)
            .unwrap()
            .windows(id.len())
            .any(|w| w == id.as_bytes())
    }

    #[test]
    fn source_dir_maps_the_module_that_ran_and_honours_replay_options() {
        static NIM_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _nim = NIM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let sb = Sandbox::new();
        fake_sui_writes(&sb, &computation_trace());
        let source_dir = flow_test_package();
        // CONTROL: the first `.move` file a directory walk finds is not the
        // module this trace runs, so taking that file would record the wrong
        // source.
        let mut move_files: Vec<_> = walkdir_move_files(&source_dir);
        move_files.sort();
        assert_ne!(
            move_files.first().unwrap().file_name().unwrap(),
            "flow_test.move",
            "{move_files:?}"
        );

        let output = sb.run(&[
            "replay",
            "--digest",
            DIGEST,
            "--source-dir",
            source_dir.to_str().unwrap(),
            "--recording-id",
            RECORDING_ID,
            "--out-dir",
            sb.out.to_str().unwrap(),
        ]);
        assert!(
            output.status.success(),
            "replay --source-dir should succeed; stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        let ct = container(&sb.out);
        let doc = positions(&ct);
        let paths: Vec<&str> = doc["paths"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p.as_str().unwrap())
            .collect();
        assert!(
            paths.iter().any(|p| p.ends_with("flow_test.move")),
            "the running module's source must be recorded; paths={paths:?}"
        );
        assert!(
            !paths
                .iter()
                .any(|p| p.ends_with("address_literals_test.move")),
            "the first .move file found must not be taken; paths={paths:?}"
        );

        let lines: Vec<i64> = doc["line"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l.as_i64().unwrap())
            .collect();
        assert!(
            lines.len() > 1,
            "source mapping must produce more than the entry step; lines={lines:?}"
        );
        assert!(
            lines.iter().any(|&l| (135..=145).contains(&l)),
            "steps must land on test_computation's source lines; lines={lines:?}"
        );
        // CONTROL: without per-PC source mapping every step sits on line 1.
        assert!(
            lines.iter().any(|&l| l != 1),
            "mapping collapsed to line 1: {lines:?}"
        );

        let names = function_names(&doc);
        assert!(
            names.iter().any(|n| n.ends_with("test_computation")),
            "function names={names:?}"
        );
        assert!(
            recording_holds_id(&ct, RECORDING_ID),
            "--recording-id must be written into the --source-dir recording"
        );
    }

    #[test]
    fn source_dir_refuses_a_trace_over_max_trace_bytes() {
        let sb = Sandbox::new();
        fake_sui_writes(&sb, &computation_trace());
        let source_dir = flow_test_package();
        let output = sb.run(&[
            "replay",
            "--digest",
            DIGEST,
            "--source-dir",
            source_dir.to_str().unwrap(),
            "--max-trace-bytes",
            "1",
            "--out-dir",
            sb.out.to_str().unwrap(),
        ]);
        assert!(
            !output.status.success(),
            "--source-dir must honour --max-trace-bytes; stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(replay::TRACE_TOO_LARGE),
            "stderr should name TRACE-TOO-LARGE; got {stderr}"
        );
        assert!(
            !sb.out.exists() || fs::read_dir(&sb.out).unwrap().next().is_none(),
            "a refused trace must write nothing"
        );
    }

    #[test]
    fn source_dir_refuses_a_header_only_trace() {
        let sb = Sandbox::new();
        let header = sb.bin.join("header.json.zst");
        let mut encoder = zstd::Encoder::new(fs::File::create(&header).unwrap(), 1).unwrap();
        encoder.write_all(b"{\"version\":3}\n").unwrap();
        encoder.finish().unwrap();
        fake_sui_writes(&sb, &header);
        let source_dir = flow_test_package();
        let output = sb.run(&[
            "replay",
            "--digest",
            DIGEST,
            "--source-dir",
            source_dir.to_str().unwrap(),
            "--out-dir",
            sb.out.to_str().unwrap(),
        ]);
        assert!(
            !output.status.success(),
            "--source-dir must refuse a header-only trace; stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(replay::NO_TRACE_EVENTS),
            "stderr should name NO-TRACE-EVENTS; got {stderr}"
        );
        assert!(
            !sb.out.exists() || fs::read_dir(&sb.out).unwrap().next().is_none(),
            "a refused trace must write nothing"
        );
    }

    fn walkdir_move_files(dir: &Path) -> Vec<PathBuf> {
        walkdir::WalkDir::new(dir)
            .into_iter()
            .filter_map(|e| e.ok())
            .map(|e| e.path().to_path_buf())
            .filter(|p| p.extension().is_some_and(|ext| ext == "move"))
            .collect()
    }
}
