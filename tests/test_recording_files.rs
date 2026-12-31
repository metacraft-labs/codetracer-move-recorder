//! What a recording's `files/` holds, and what an output folder's `files/`
//! may be replaced by.

use std::path::Path;
use std::sync::Mutex;

use codetracer_move_recorder::converter;
use codetracer_move_recorder::source_map::SourceMapResolver;

static NIM_TEST_LOCK: Mutex<()> = Mutex::new(());

const TRACE: &str = concat!(
    r#"{"version":3}"#,
    "\n",
    r#"{"OpenFrame":{"frame":{"frame_id":1,"function_name":"f","module":{"address":"0x0","name":"m"},"type_instantiation":[],"parameters":[],"return_types":[],"locals_types":[],"is_native":false},"gas_left":1000}}"#,
    "\n",
    r#"{"Instruction":{"type_parameters":[],"pc":0,"gas_left":900,"instruction":"Ret"}}"#,
    "\n",
    r#"{"CloseFrame":{"frame_id":1,"return_":[],"gas_left":1}}"#,
);

fn record(source: &Path, out: &Path) -> eyre::Result<()> {
    let _nim = NIM_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // The trace's one instruction stands on line 1 of the source, so the
    // source is a file a step stands on.
    let source_map = SourceMapResolver::from_entries(vec![(
        "m".to_string(),
        0,
        source.display().to_string(),
        1,
    )]);
    converter::convert_trace(TRACE.as_bytes(), &source_map, source, out)
}

#[test]
fn a_relative_source_is_carried_under_its_relative_name() {
    // Tests run in the crate's folder, so this path is relative to it.
    let source = Path::new("test-programs/move/flow_test/sources/abilities_test.move");
    assert!(source.is_relative() && source.is_file());
    let out = tempfile::tempdir().unwrap();
    record(source, out.path()).unwrap();
    assert_eq!(
        std::fs::read(out.path().join("files").join(source)).unwrap(),
        std::fs::read(source).unwrap()
    );
}

#[test]
fn a_files_folder_without_a_recording_beside_it_is_not_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir_all(out.join("files")).unwrap();
    std::fs::write(out.join("files/mine.txt"), "mine").unwrap();
    let source = Path::new("test-programs/move/flow_test/sources/abilities_test.move");
    let refused = record(source, &out).unwrap_err().to_string();
    assert!(refused.contains("files/"), "{refused}");
    assert_eq!(
        std::fs::read_to_string(out.join("files/mine.txt")).unwrap(),
        "mine"
    );

    // CONTROL: beside a recording, files/ is the recording's and is
    // replaced.
    record(source, &out.join("rec")).unwrap();
    record(source, &out.join("rec")).unwrap();
    assert!(out.join("rec/files").join(source).is_file());
}
