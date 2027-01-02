//! Which files a local package's recording takes its sources from: Move
//! source files of the package's own project, whatever the build names.

// `sui` is a shell script here, and some files are links.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use codetracer_trace_writer_nim::NimTraceReaderHandle;
use sha2::{Digest, Sha256};

const OWN: &str = "module 0x0::m {\n    fun f() {\n        g!();\n    }\n}\n";
/// A file with the same ranges that is no part of the package.
const PLANTED: &str = "planted 0x0::m {\n    fun f() {\n        g!();\n    }\n}\n";
const MACROS: &str = "module 0x0::n {\n    public macro fun g() {\n        1;\n    }\n}\n";

/// One function that runs two instructions.
const TRACE: &str = concat!(
    r#"{"version":3}"#,
    "\n",
    r#"{"OpenFrame":{"frame":{"frame_id":1,"function_name":"f","module":{"address":"0x0","name":"m"},"binary_member_index":0,"type_instantiation":[],"parameters":[],"return_types":[],"locals_types":[],"is_native":false},"gas_left":1000}}"#,
    "\n",
    r#"{"Instruction":{"type_parameters":[],"pc":0,"gas_left":900,"instruction":"Nop"}}"#,
    "\n",
    r#"{"Instruction":{"type_parameters":[],"pc":1,"gas_left":800,"instruction":"Ret"}}"#,
    "\n",
    r#"{"CloseFrame":{"frame_id":1,"return_":[],"gas_left":1}}"#,
    "\n",
);

/// The folder of address 0 in a replay.
const PACKAGE: &str = "0x0000000000000000000000000000000000000000000000000000000000000000";

/// What a recording lists in place of a source that is not used.
const NO_SOURCE: &str = "source-not-used.move/..";

/// The trace without its instructions: its one step is on the recording's
/// source file.
fn trace_of_a_call() -> String {
    let lines = TRACE.lines().filter(|line| !line.contains("Instruction"));
    lines.map(|line| format!("{line}\n")).collect()
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// `repo/pkg`, a built package, and files beside it.
struct Folders {
    _dir: tempfile::TempDir,
    root: PathBuf,
    /// The user's home folder, below `root`.
    home: &'static str,
    /// Where the recorder runs, below `root`.
    workdir: &'static str,
}

/// A finished recording.
struct Recording {
    /// The texts in `files/`, by the path of the file they are of.
    carried: BTreeMap<PathBuf, String>,
    /// The paths the recording lists.
    listed: Vec<PathBuf>,
    /// The name of its container.
    name: String,
    /// The listed path of every step.
    stepped: Vec<PathBuf>,
    stderr: String,
}

impl Folders {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let pkg = root.join("repo/pkg");
        write(&pkg.join("Move.toml"), "[package]\nname = \"pkg\"\n");
        write(&pkg.join("sources/m.move"), OWN);
        write(&pkg.join("traces/pkg__m__f.json"), TRACE);
        write(&root.join("repo/beside/b.move"), PLANTED);
        write(&root.join("outside/o.move"), PLANTED);
        fs::create_dir(root.join("home")).unwrap();
        let folders = Self {
            _dir: dir,
            root,
            home: "home",
            workdir: "",
        };
        folders.build(&pkg.join("sources/m.move"));
        folders
    }

    fn pkg(&self) -> PathBuf {
        self.root.join("repo/pkg")
    }

    /// Write the module's debug info: pc 0 is on line 3 of the module's own
    /// file, named as `source`, and pc 1 on line 3 of the macro's file.
    fn build(&self, source: &Path) {
        let hash = |text: &str| -> String {
            let digest = Sha256::digest(text.as_bytes());
            digest.iter().map(|b| format!("{b:02x}")).collect()
        };
        let at = |text: &str, needle: &str| {
            let start = text.find(needle).unwrap();
            serde_json::json!({"file_hash": hash(text), "start": start, "end": start + 1})
        };
        let info = serde_json::json!({
            "from_file_path": source,
            "definition_location": at(OWN, "m {"),
            "module_name": ["0x0", "m"],
            "function_map": {"0": {
                "definition_location": at(OWN, "f()"),
                "parameters": [],
                "locals": [],
                "code_map": {"0": at(OWN, "g!"), "1": at(MACROS, "1;")},
            }}
        });
        let build = self.pkg().join("build/pkg");
        write(&build.join("debug_info/m.json"), &info.to_string());
        write(&build.join("sources/dependencies/n/n.move"), MACROS);
    }

    /// Record the package's tests; its build and trace are there already.
    fn record(&self) -> Recording {
        let sui = self.root.join("sui");
        fs::write(&sui, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&sui, fs::Permissions::from_mode(0o755)).unwrap();
        self.run("record", &[&self.pkg().join("sources/m.move")])
    }

    /// Run the recorder with `args`. It has to end by itself.
    fn start(&self, command: &str, args: &[&Path]) -> Output {
        let out = self.root.join("out");
        if out.exists() {
            fs::remove_dir_all(&out).unwrap();
        }
        let log = self.root.join("stderr");
        let mut run = Command::new(env!("CARGO_BIN_EXE_codetracer-move-recorder"))
            .arg(command)
            .args(args)
            .arg("--out-dir")
            .arg(&out)
            .current_dir(self.root.join(self.workdir))
            .env("CODETRACER_MOVE_CLI", self.root.join("sui"))
            .env("HOME", self.root.join(self.home))
            .stdout(Stdio::null())
            .stderr(fs::File::create(&log).unwrap())
            .spawn()
            .expect("run the recorder");
        let started = Instant::now();
        let status = loop {
            if let Some(status) = run.try_wait().unwrap() {
                break status;
            }
            if started.elapsed() > Duration::from_secs(60) {
                run.kill().unwrap();
                run.wait().unwrap();
                panic!("the recorder did not end");
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        Output {
            status,
            stdout: Vec::new(),
            stderr: fs::read(&log).unwrap(),
        }
    }

    /// Run the recorder with `args` and read what it wrote.
    fn run(&self, command: &str, args: &[&Path]) -> Recording {
        let run = self.start(command, args);
        let out = self.root.join("out");
        let stderr = String::from_utf8(run.stderr).unwrap();
        assert!(run.status.success(), "{stderr}");

        let files = out.join("files");
        // A recording that carries no text has no such folder.
        let folder = files.is_dir().then(|| walkdir::WalkDir::new(&files));
        let carried = folder
            .into_iter()
            .flatten()
            .map(|entry| entry.unwrap())
            .filter(|entry| entry.file_type().is_file())
            .map(|entry| {
                let name = entry.path().strip_prefix(&files).unwrap();
                let text = fs::read_to_string(entry.path()).unwrap();
                // A replay's files and the listings have relative names.
                let is_relative = ["listings", PACKAGE]
                    .iter()
                    .any(|first| name.starts_with(first));
                let root = if is_relative { "" } else { "/" };
                (Path::new(root).join(name), text)
            })
            .collect();
        let container = fs::read_dir(&out)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|e| e == "ct"))
            .unwrap();
        let reader = NimTraceReaderHandle::open(container.to_str().unwrap()).expect("open");
        let listed: Vec<PathBuf> = (0..reader.path_count())
            .map(|id| PathBuf::from(reader.path(id).unwrap()))
            .collect();
        let n = reader.step_count();
        let mut ids = vec![0; n as usize];
        let (mut lines, mut columns) = (ids.clone(), ids.clone());
        reader
            .step_locations_with_columns(0, n, &mut ids, &mut lines, &mut columns)
            .unwrap();
        let stepped = ids.iter().map(|id| listed[*id as usize].clone()).collect();
        Recording {
            name: container.file_stem().unwrap().to_str().unwrap().to_string(),
            carried,
            listed,
            stepped,
            stderr,
        }
    }

    /// The module's own file and the macro's, as an ordinary recording
    /// carries them.
    fn own_files(&self) -> BTreeMap<PathBuf, String> {
        let pkg = self.pkg();
        BTreeMap::from([
            (pkg.join("sources/m.move"), OWN.to_string()),
            (
                pkg.join("build/pkg/sources/dependencies/n/n.move"),
                MACROS.to_string(),
            ),
        ])
    }

    /// The build names `source` for another module than the named one's.
    fn assert_refused_beside_the_named(&self, source: &Path) {
        let info = self.pkg().join("build/pkg/debug_info");
        let own = fs::read_to_string(info.join("m.json")).unwrap();
        self.build(source);
        let other = fs::read_to_string(info.join("m.json")).unwrap();
        write(
            &info.join("other.json"),
            &other.replace(r#"["0x0","m"]"#, r#"["0x0","other"]"#),
        );
        write(&info.join("m.json"), &own);
        let recording = self.record();
        recording.assert_does_not_have(source, "it is outside");
        recording.assert_lists_what_it_carries();
    }

    /// The build names `source`, which must not be used: the recording is
    /// the ordinary one, and a warning names the file.
    fn assert_refused(&self, source: &Path, reason: &str) {
        self.build(source);
        let recording = self.record();
        let warning = format!("{} is not used as a source: {reason}", source.display());
        assert!(
            recording.stderr.contains(&warning),
            "{warning}\n{}",
            recording.stderr
        );
        assert!(!recording.stderr.contains("planted"));
        assert_eq!(recording.carried, self.own_files());
        recording.assert_lists_what_it_carries();
    }
}

fn make_pipe(path: &Path) {
    assert!(Command::new("mkfifo").arg(path).status().unwrap().success());
}

impl Recording {
    fn assert_does_not_have(&self, source: &Path, reason: &str) {
        let warning = format!("{} is not used as a source: {reason}", source.display());
        assert!(self.stderr.contains(&warning), "{warning}\n{}", self.stderr);
        assert!(!self.carried.values().any(|text| text.contains("planted")));
        assert!(!self.listed.iter().any(|path| path == source));
        assert!(
            !self.listed.iter().any(|path| path == Path::new(NO_SOURCE)),
            "{:?}",
            self.listed
        );
    }

    /// Apart from `file` the recording has listings only.
    fn assert_has_of_files_only(&self, file: &Path) {
        let is_listing = |path: &Path| path.starts_with("listings");
        for path in &self.listed {
            assert!(path == file || is_listing(path), "{}", path.display());
        }
        for path in self.carried.keys() {
            assert!(path == file || is_listing(path), "{}", path.display());
        }
        assert!(self.stepped.iter().all(|p| self.carried.contains_key(p)));
    }

    fn assert_lists_what_it_carries(&self) {
        let mut listed = self.listed.clone();
        listed.sort();
        let carried: Vec<_> = self.carried.keys().cloned().collect();
        assert_eq!(listed, carried);
        assert!(!self.stepped.is_empty());
        assert!(self.stepped.iter().all(|p| self.carried.contains_key(p)));
    }
}

#[test]
fn a_package_is_recorded_on_its_own_sources() {
    let folders = Folders::new();
    let recording = folders.record();
    assert_eq!(recording.carried, folders.own_files());
    recording.assert_lists_what_it_carries();
    assert!(
        !recording.stderr.contains("warning"),
        "{}",
        recording.stderr
    );
}

#[test]
fn a_source_outside_of_the_project_is_not_used() {
    let folders = Folders::new();
    folders.assert_refused(&folders.root.join("outside/o.move"), "it is outside");
}

#[test]
fn a_path_that_leads_out_of_the_project_is_not_used() {
    let folders = Folders::new();
    let path = folders.pkg().join("sources/../../../outside/o.move");
    folders.assert_refused(&path, "it is outside");
}

#[test]
fn a_link_that_leads_out_of_the_project_is_not_used() {
    let folders = Folders::new();
    let link = folders.pkg().join("sources/linked.move");
    symlink(folders.root.join("outside/o.move"), &link).unwrap();
    folders.assert_refused(&link, "it is outside");
}

#[test]
fn a_file_that_is_no_move_source_is_not_used() {
    let folders = Folders::new();
    let text = folders.pkg().join("notes.txt");
    write(&text, PLANTED);
    folders.assert_refused(&text, "it is no .move file");
    let link = folders.pkg().join("sources/linked.move");
    symlink(&text, &link).unwrap();
    folders.assert_refused(&link, "it is no .move file");
}

/// In one repository, a package's source can be beside the package.
#[test]
fn a_source_elsewhere_in_the_repository_is_used() {
    let folders = Folders::new();
    let beside = folders.root.join("repo/beside/b.move");
    folders.assert_refused(&beside, "it is outside");

    fs::create_dir(folders.root.join("repo/.git")).unwrap();
    let recording = folders.record();
    assert_eq!(recording.carried.get(&beside).unwrap(), PLANTED);
    assert!(
        !recording.stderr.contains("warning"),
        "{}",
        recording.stderr
    );
}

/// The build's copy of a source is found by its hash, so a link there can
/// only lead to a text that is known.
#[test]
fn a_linked_copy_outside_of_the_project_is_not_used() {
    let folders = Folders::new();
    let copy = folders
        .pkg()
        .join("build/pkg/sources/dependencies/n/n.move");
    write(&folders.root.join("outside/n.move"), MACROS);
    fs::remove_file(&copy).unwrap();
    symlink(folders.root.join("outside/n.move"), &copy).unwrap();
    let recording = folders.record();
    let warning = format!("{} is not used as a source: it is outside", copy.display());
    assert!(recording.stderr.contains(&warning), "{}", recording.stderr);
    assert!(!recording.carried.contains_key(&copy));
    assert!(!recording.listed.contains(&copy));
}

/// A home folder in git, or with a `Move.toml`, does not make every file in
/// it a part of the package.
#[test]
fn the_home_folder_is_no_project() {
    for mark in [".git", "Move.toml"] {
        let mut folders = Folders::new();
        folders.home = "repo";
        write(&folders.root.join("repo").join(mark), "");
        fs::remove_file(folders.pkg().join("Move.toml")).unwrap();
        // The recorder finds a package by its `Move.toml`, so one that has
        // none is found by the one at home.
        if mark == ".git" {
            write(&folders.pkg().join("Move.toml"), "");
        } else {
            write(&folders.root.join("repo/traces/pkg__m__f.json"), TRACE);
        }
        folders.assert_refused(&folders.root.join("repo/beside/b.move"), "it is outside");
    }
}

/// The user can name a file in any folder, and only a Move source.
#[test]
fn a_named_source_is_used_if_it_is_a_move_file() {
    let folders = Folders::new();
    let trace = folders.pkg().join("traces/call.json");
    write(&trace, &trace_of_a_call());
    let flag = Path::new("--source");
    let outside = folders.root.join("outside/o.move");
    let recording = folders.run("record", &[&trace, flag, &outside]);
    assert_eq!(recording.carried.get(&outside).unwrap(), PLANTED);

    let text = folders.root.join("outside/notes.txt");
    write(&text, PLANTED);
    let link = folders.root.join("outside/linked.move");
    symlink(&text, &link).unwrap();
    for source in [text, link] {
        let recording = folders.run("record", &[&trace, flag, &source]);
        recording.assert_does_not_have(&source, "it is no .move file");
        // The call is on the listing of its module.
        recording.assert_lists_what_it_carries();
        assert!(recording.stepped[0].starts_with("listings"));
    }

    // Where every step has its source, nothing is listed for the named one.
    fs::remove_file(&trace).unwrap();
    let named = folders.pkg().join("sources/named.move");
    symlink(folders.root.join("outside/notes.txt"), &named).unwrap();
    folders.record();
    let recording = folders.run("record", &[&named]);
    recording.assert_does_not_have(&named, "it is no .move file");
    assert_eq!(recording.carried, folders.own_files());
    recording.assert_lists_what_it_carries();
}

/// A call of a function in another module that runs no instruction has no
/// step. The listing of that module is listed, so its text is there too.
#[test]
fn a_listing_without_a_step_has_its_text() {
    let frame = TRACE.lines().nth(1).unwrap();
    let inner = frame.replace(r#""frame_id":1"#, r#""frame_id":2"#).replace(
        r#"{"address":"0x0","name":"m"}"#,
        r#"{"address":"0x2","name":"x"}"#,
    );
    let close = r#"{"CloseFrame":{"frame_id":2,"return_":[],"gas_left":1}}"#;
    let ret = TRACE.lines().nth(3).unwrap();
    let with_call = |trace: &str| trace.replace(ret, &format!("{inner}\n{close}\n{ret}"));
    let assert_has_it = |recording: &Recording, name: &str| {
        let listing = Path::new(name);
        assert!(recording.listed.iter().any(|path| path == listing));
        assert!(!recording.stepped.iter().any(|path| path == listing));
        let text = recording.carried.get(listing).expect("the listing's text");
        assert!(text.contains("::x: the instructions"), "{text}");
        assert!(text.contains("fun f"), "{text}");
        let mut listings = recording
            .listed
            .iter()
            .filter(|p| p.starts_with("listings"));
        assert!(listings.all(|path| recording.carried.contains_key(path)));
    };

    let folders = Folders::new();
    write(
        &folders.pkg().join("traces/pkg__m__f.json"),
        &with_call(TRACE),
    );
    assert_has_it(&folders.record(), "listings/0x2/x.listing");

    let trace = folders.root.join("traces/ready.json");
    write(&trace, &with_call(TRACE));
    let recording = folders.run("record", &[&trace]);
    assert_has_it(&recording, "listings/0x2/x.listing");

    let (folders, replay, _) = a_kept_replay();
    let file = replay.join("Abc/trace.json.zst");
    let kept = zstd::decode_all(fs::File::open(&file).unwrap()).unwrap();
    let inner = inner.replace(
        r#""binary_member_index""#,
        r#""version_id":"0x3","binary_member_index""#,
    );
    let called = format!("{inner}\n{close}\n{ret}");
    let kept = String::from_utf8(kept).unwrap().replace(ret, &called);
    fs::write(&file, zstd::encode_all(kept.as_bytes(), 0).unwrap()).unwrap();
    let recording = folders.run("replay", &replay_args(&replay));
    assert_has_it(&recording, "listings/0x3/x.listing");
}

/// Without a call there is no listing either. The recording has a name then
/// that stands for no file, here or anywhere.
#[test]
fn a_recording_without_a_source_or_a_listing_opens() {
    let folders = Folders::new();
    let trace = folders.root.join("traces/empty.json");
    let header = TRACE.lines().next().unwrap();
    write(&trace, &format!("{header}\n"));
    let text = folders.root.join("outside/notes.txt");
    write(&text, PLANTED);
    let recording = folders.run("record", &[&trace, Path::new("--source"), &text]);
    let none = Path::new(NO_SOURCE);
    assert_eq!(recording.listed, [none]);
    assert_eq!(recording.stepped, [none]);
    assert!(recording.carried.is_empty());
    assert_eq!(
        codetracer_move_recorder::converter::recording_file_name(none),
        None
    );
}

/// The user names a source that is a link to a file outside. It is used like
/// any other, also where the package's debug info names it.
#[test]
fn a_named_source_outside_of_the_project_is_used() {
    let folders = Folders::new();
    let named = folders.pkg().join("sources/m.move");
    fs::rename(&named, folders.root.join("outside/m.move")).unwrap();
    symlink(folders.root.join("outside/m.move"), &named).unwrap();
    let recording = folders.record();
    assert_eq!(recording.carried, folders.own_files());
    recording.assert_lists_what_it_carries();
    assert!(
        !recording.stderr.contains("warning"),
        "{}",
        recording.stderr
    );
    // Another source of that package is none the user named.
    folders.assert_refused_beside_the_named(&folders.root.join("outside/o.move"));
}

/// Debug info can name a source relative to where the recorder runs. The
/// recording lists where it is.
#[test]
fn a_relative_source_is_listed_by_its_absolute_path() {
    let mut folders = Folders::new();
    folders.workdir = "repo/pkg";
    let text = OWN.replace("module", "MODULE");
    write(&folders.pkg().join("more/deep/x.move"), &text);
    symlink("more/deep", folders.pkg().join("d")).unwrap();
    write(&folders.pkg().join("more/up.move"), &text);
    write(&folders.pkg().join("a\\up.move"), &text);
    for source in ["more/up.move", "d/../up.move", "a\\up.move"] {
        let listed = folders.pkg().join(source);
        folders.build(Path::new(source));
        let recording = folders.record();
        assert!(
            recording.listed.contains(&listed),
            "{source}: {:?}",
            recording.listed
        );
    }
}

/// The name of a file is one line of a warning, whatever it holds.
#[test]
fn a_warning_is_one_line() {
    let folders = Folders::new();
    let name = "a\n[codetracer-move-recorder] \u{1b}[31m\u{202e}it's \"b\".txt";
    let text = folders.pkg().join("sources").join(name);
    write(&text, PLANTED);
    folders.build(&text);
    let recording = folders.record();
    let shown = "a\\n[codetracer-move-recorder] \\u{1b}[31m\\u{202e}it's \"b\".txt is not used";
    assert!(recording.stderr.contains(shown), "{}", recording.stderr);
    for control in ['\u{1b}', '\u{202e}'] {
        assert!(!recording.stderr.contains(control));
    }
}

/// Debug info and traces are files the tools wrote into the package.
#[test]
fn debug_info_and_traces_outside_of_the_project_are_not_read() {
    let folders = Folders::new();
    let info = folders.pkg().join("build/pkg/debug_info/m.json");
    let moved = folders.root.join("outside/m.json");
    fs::rename(&info, &moved).unwrap();
    symlink(&moved, &info).unwrap();
    let recording = folders.record();
    let warning = format!("{} is not used: a link leads out", info.display());
    assert!(recording.stderr.contains(&warning), "{}", recording.stderr);
    assert!(!recording.stderr.contains("as a source"));

    // A pipe is not waited for.
    fs::remove_file(&info).unwrap();
    make_pipe(&info);
    let recording = folders.record();
    assert!(recording.stderr.contains("it is no ordinary file"));

    let trace = folders.pkg().join("traces/pkg__m__f.json");
    write(&moved, r#"{"version": "a private text"}"#);
    fs::remove_file(&trace).unwrap();
    symlink(&moved, &trace).unwrap();
    let run = folders.start("record", &[&folders.pkg().join("sources/m.move")]);
    let stderr = String::from_utf8(run.stderr).unwrap();
    assert!(!run.status.success());
    let error = format!("{} is not used: a link leads out", trace.display());
    assert!(stderr.contains(&error), "{stderr}");
    assert!(!stderr.contains("private"), "{stderr}");
}

/// Without `--source` the recorder looks for a source beside the trace.
#[test]
fn a_source_beside_the_trace_is_one_of_its_project() {
    let mut folders = Folders::new();
    let trace = folders.root.join("traces/t.json");
    write(&trace, &trace_of_a_call());
    let source = trace.with_extension("move");
    write(&source, OWN);
    let recording = folders.run("record", &[&trace]);
    assert_eq!(recording.carried.get(&source).unwrap(), OWN);

    fs::remove_file(&source).unwrap();
    symlink(folders.root.join("outside/o.move"), &source).unwrap();
    let recording = folders.run("record", &[&trace]);
    recording.assert_does_not_have(&source, "it is outside");
    assert_eq!(recording.name, "t");

    // Right in the home folder there is no project; the user can name it.
    fs::remove_file(&source).unwrap();
    write(&source, OWN);
    folders.home = "traces";
    let recording = folders.run("record", &[&trace]);
    recording.assert_does_not_have(&source, "the home folder and those above it are no project");
    assert!(recording.stderr.contains("name it with --source"));
    let named = folders.run("record", &[&trace, Path::new("--source"), &source]);
    assert_eq!(named.carried.get(&source).unwrap(), OWN);
    assert!(!named.stderr.contains("warning"), "{}", named.stderr);
}

/// A folder `replay` that holds the transaction `Abc`, and its listed text.
fn a_kept_replay() -> (Folders, PathBuf, PathBuf) {
    let folders = Folders::new();
    let replay = folders.root.join("replay");
    folders.build(Path::new("unused"));
    let info = fs::read_to_string(folders.pkg().join("build/pkg/debug_info/m.json")).unwrap();
    // A replay names the package of each call.
    let trace = TRACE.replace(
        r#""binary_member_index""#,
        r#""version_id":"0x0","binary_member_index""#,
    );
    let trace = zstd::encode_all(trace.as_bytes(), 0).unwrap();
    fs::create_dir_all(replay.join("Abc")).unwrap();
    fs::write(replay.join("Abc/trace.json.zst"), trace).unwrap();
    let bytecode = replay.join("Abc").join(PACKAGE).join("bytecode");
    write(&bytecode.join("m.json"), &info);
    let file = bytecode.join("m.mvb");
    write(&file, OWN);
    (folders, replay, Path::new(PACKAGE).join("bytecode/m.mvb"))
}

fn replay_args(replay: &Path) -> Vec<&Path> {
    let args = ["--digest", "Abc", "--node", "none", "--replay-dir"].map(Path::new);
    [&args[..], &[replay]].concat()
}

/// A replayed transaction has its texts in the replay's folder.
#[test]
fn a_replay_is_recorded_on_the_texts_in_its_folder() {
    let (mut folders, replay, listed) = a_kept_replay();
    let args = replay_args(&replay);
    let bytecode = replay.join("Abc").join(PACKAGE).join("bytecode");
    let file = bytecode.join("m.mvb");
    let recording = folders.run("replay", &args);
    assert_eq!(recording.carried.get(&listed).unwrap(), OWN);

    // The folder is kept: recorded again, also from inside it, where the
    // listed name leads to the file, it has its text.
    folders.workdir = "replay/Abc";
    let again = folders.run("replay", &args);
    assert_eq!(again.carried, recording.carried);
    assert_eq!(again.listed, recording.listed);
    assert!(!again.stderr.contains("is not used"), "{}", again.stderr);
    folders.workdir = "";

    // The same text, in a file that is not in the folder.
    let outside = folders.root.join("outside/bytecode");
    fs::create_dir(&outside).unwrap();
    for name in ["m.json", "m.mvb"] {
        fs::copy(bytecode.join(name), outside.join(name)).unwrap();
    }
    fs::remove_file(&file).unwrap();
    symlink(outside.join("m.mvb"), &file).unwrap();
    for _ in ["the file is a link", "its folder is a link"] {
        let recording = folders.run("replay", &args);
        assert!(
            recording.stderr.contains("it is behind a link"),
            "{}",
            recording.stderr
        );
        assert!(!recording.carried.contains_key(&listed));
        assert!(!recording.listed.contains(&listed));
        if bytecode.is_symlink() {
            break;
        }
        fs::remove_dir_all(&bytecode).unwrap();
        symlink(&outside, &bytecode).unwrap();
    }
}

/// The folder the user named counts, not the transaction's below it.
#[test]
fn a_replay_is_read_from_the_folder_the_user_named() {
    let (mut folders, replay, listed) = a_kept_replay();
    let args = replay_args(&replay);
    for home in ["replay", "replay/Abc"] {
        folders.home = home;
        let recording = folders.run("replay", &args);
        assert!(!recording.carried.contains_key(&listed));
        assert!(!recording.listed.contains(&listed));
        assert!(recording.stderr.contains("no project"));
    }
    folders.home = "home";

    // A link to the named folder is the user's; one below it is none.
    let linked = folders.root.join("linked");
    symlink(&replay, &linked).unwrap();
    let recording = folders.run("replay", &replay_args(&linked));
    assert_eq!(recording.carried.get(&listed).unwrap(), OWN);
    fs::rename(replay.join("Abc"), folders.root.join("outside/Abc")).unwrap();
    symlink(folders.root.join("outside/Abc"), replay.join("Abc")).unwrap();
    let run = folders.start("replay", &args);
    let stderr = String::from_utf8(run.stderr).unwrap();
    assert!(!run.status.success());
    assert!(
        stderr.contains("Abc is not used: it is behind a link"),
        "{stderr}"
    );
}

/// The debug info of a replay is read like its texts, and an error says
/// where it is wrong, not what is there.
#[test]
fn debug_info_of_a_replay_is_an_ordinary_file() {
    let (folders, replay, listed) = a_kept_replay();
    let args = replay_args(&replay);
    let info = replay.join("Abc").join(PACKAGE).join("bytecode/m.json");
    let private = r#"{"module_name": "a private text"}"#;
    fs::write(&info, private).unwrap();
    let recording = folders.run("replay", &args);
    let place = "not of the expected form at line 1, column 32";
    assert!(recording.stderr.contains(place), "{}", recording.stderr);
    assert!(!recording.stderr.contains("private"));
    assert!(!recording.listed.contains(&listed));

    let outside = folders.root.join("outside/p.json");
    fs::rename(&info, &outside).unwrap();
    symlink(&outside, &info).unwrap();
    let recording = folders.run("replay", &args);
    assert!(recording.stderr.contains("it is behind a link"));
    assert!(!recording.stderr.contains("private"));

    fs::remove_file(&info).unwrap();
    make_pipe(&info);
    let recording = folders.run("replay", &args);
    assert!(recording.stderr.contains("it is no ordinary file"));

    let identity = replay.join("Abc/replay.json");
    symlink(&outside, &identity).unwrap();
    let run = folders.start("replay", &args);
    let stderr = String::from_utf8(run.stderr).unwrap();
    assert!(!run.status.success());
    assert!(stderr.contains("it is behind a link"), "{stderr}");
    assert!(!stderr.contains("private"), "{stderr}");
}

/// A package right in the home folder has no project: of its files, the
/// recording has the one the user named.
#[test]
fn of_a_package_in_the_home_folder_only_the_named_file_is_listed() {
    let mut folders = Folders::new();
    folders.home = "repo/pkg";
    let named = folders.pkg().join("sources/m.move");
    let other = folders.root.join("outside/o.move");
    for source in [&named, &other] {
        folders.build(source);
        let recording = folders.record();
        recording.assert_has_of_files_only(&named);
        assert_eq!(recording.carried.get(&named).unwrap(), OWN);
        for refused in [&named, &other] {
            let warning = format!("{} is not used as a source", refused.display());
            let is_refused = recording.stderr.contains(&warning);
            assert_eq!(is_refused, refused == &other && source == &other);
        }
    }
}

/// The package's other source is a link to a file outside. The compiler
/// follows it; the recording does not, whether the test runs its code or not.
#[test]
fn a_linked_source_of_the_package_is_left_out_used_or_not() {
    for is_used in [true, false] {
        let folders = Folders::new();
        let pkg = folders.pkg();
        let link = pkg.join("sources/other.move");
        symlink(folders.root.join("outside/o.move"), &link).unwrap();
        folders.build(&link);
        let info = pkg.join("build/pkg/debug_info/m.json");
        let other = fs::read_to_string(&info)
            .unwrap()
            .replace(r#"["0x0","m"]"#, r#"["0x0","other"]"#);
        assert!(other.contains("other\"]"));
        write(&pkg.join("build/pkg/debug_info/other.json"), &other);
        folders.build(&pkg.join("sources/m.move"));
        if is_used {
            let trace = TRACE.replace(r#""name":"m""#, r#""name":"other""#);
            write(&pkg.join("traces/pkg__m__f.json"), &trace);
        }

        let recording = folders.record();
        recording.assert_does_not_have(&link, "it is outside");
        if is_used {
            let own = folders.own_files();
            let is_own = |p: &PathBuf| own.contains_key(p) || p.starts_with("listings");
            assert!(
                recording.listed.iter().all(is_own),
                "{:?}",
                recording.listed
            );
        } else {
            assert_eq!(recording.carried, folders.own_files());
            recording.assert_lists_what_it_carries();
        }
    }
}
