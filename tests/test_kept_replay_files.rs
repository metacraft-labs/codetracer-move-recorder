//! What the recorder writes into a kept `--replay-dir` are ordinary files,
//! whole ones, in that folder: a link in the place of one is replaced, and
//! what it leads to stays as it is.
//!
//! MOCK JUSTIFICATION: `sui`, `aptos` and `curl` are small shell scripts,
//! as in `test_replay_temp_dirs.rs`: the real ones need a live node. They
//! write committed traces and disassemblies, through links as the real ones
//! do. Everything the recorder does with them runs unmocked.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const DIGEST: &str = "KeptFilesDigest";
const PACKAGE: &str = "0x0000000000000000000000000000000000000000000000000000000000000001";
const RUNNING: &str = "replay.in-progress";
const FAILED: &str = "trace.json.failed";
const IDENTITY: &str = "replay.json";
const SUI: [&str; 3] = ["replay", "--digest", DIGEST];
const APTOS: [&str; 3] = ["aptos-replay", "--txn-version", "42"];
const OUTSIDE: &str = "a file outside of the replay";

/// What `curl` answers with: the bytecode of every module.
const BYTECODE: [u8; 4] = [0xa1, 0x1c, 0xeb, 0x0b];

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Wait until `done`, for a minute at most.
fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < Duration::from_secs(60), "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn is_ordinary(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|found| found.is_file())
}

struct Sandbox {
    _dir: tempfile::TempDir,
    root: PathBuf,
    kept: PathBuf,
}

impl Sandbox {
    /// Tools whose replay writes a trace and ends with `exit`.
    fn new(exit: i32) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for name in ["bin", "kept", "outside", "tmp"] {
            fs::create_dir(root.join(name)).unwrap();
        }
        let sb = Self {
            _dir: dir,
            kept: root.join("kept"),
            root,
        };
        let root = sb.root.display();
        // While the replay runs, its mark is copied to `seen`.
        let see = format!(
            "if [ -f \"$mark\" ] && [ ! -L \"$mark\" ]; then cat \"$mark\" > '{root}/seen'; fi"
        );
        let traces = manifest_dir().join("test-programs/move/flow_test/traces");
        let trace = traces.join("flow_test__flow_test__test_arithmetic.json.zst");
        sb.script(
            "sui",
            &format!(
                "[ \"$1\" = replay ] || exit 0\n\
                 while [ $# -gt 0 ]; do\n\
                   case \"$1\" in -o) out=$2 ;; --digest) digest=$2 ;; esac; shift\n\
                 done\n\
                 mkdir -p \"$out/$digest\"; mark=$out/$digest/{RUNNING}\n{see}\n\
                 cat '{}' > \"$out/$digest/trace.json.zst\"; exit {exit}\n",
                trace.display()
            ),
        );
        let fixture = manifest_dir().join("tests/fixtures/aptos-7881330395");
        let trace = fs::File::open(fixture.join("trace.json.zst")).unwrap();
        fs::write(sb.root.join("trace.json"), zstd::decode_all(trace).unwrap()).unwrap();
        sb.script(
            "aptos",
            &format!(
                "command=$2\n\
                 while [ $# -gt 0 ]; do\n\
                   case \"$1\" in --trace) trace=$2 ;; --bytecode-path) mv=$2 ;; --output-dir) out=$2 ;; esac; shift\n\
                 done\n\
                 case $command in\n\
                 replay) mark=$(dirname \"$trace\")/{RUNNING}\n{see}\n\
                   cat '{root}/trace.json' > \"$trace\"; exit {exit} ;;\n\
                 disassemble) name=$(basename \"$mv\").masm; cat '{}'/\"$name\" > \"$out/$name\" ;;\n\
                 esac\n",
                fixture.join(PACKAGE).join("bytecode").display()
            ),
        );
        sb.answer(&BYTECODE);
        sb
    }

    fn script(&self, name: &str, body: &str) {
        let path = self.root.join("bin").join(name);
        fs::write(&path, format!("#!/bin/sh\nset -e\n{body}")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Have `tool` do `first` each time it is to replay.
    fn before_the_replay(&self, tool: &str, first: &str) {
        let bin = self.root.join("bin");
        fs::rename(bin.join(tool), bin.join("the-tool")).unwrap();
        self.script(
            tool,
            &format!(
                "if [ \"$1\" = replay ] || [ \"$2\" = replay ]; then\n{first}\nfi\n\
                 exec '{}/the-tool' \"$@\"\n",
                bin.display()
            ),
        );
    }

    /// Let the node answer every request for a module with `bytecode`.
    fn answer(&self, bytecode: &[u8]) {
        let hex: String = bytecode.iter().map(|b| format!("{b:02x}")).collect();
        let answer = self.root.join("answer");
        fs::write(&answer, format!("{{\"bytecode\":\"0x{hex}\"}}")).unwrap();
        self.script("curl", &format!("cat '{}'\n", answer.display()));
    }

    /// Run the recorder; `before` is what the shell does first.
    fn run_after(&self, before: &str, args: &[&str]) -> Output {
        let mut run = self.command(before, args);
        run.output().expect("run the recorder")
    }

    fn command(&self, before: &str, args: &[&str]) -> Command {
        let path = std::env::var("PATH").unwrap_or_default();
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg(format!("{before}\nexec \"$0\" \"$@\""))
            .arg(env!("CARGO_BIN_EXE_codetracer-move-recorder"))
            .args(args)
            .arg("--replay-dir")
            .arg(&self.kept)
            .arg("--out-dir")
            .arg(self.root.join("out"))
            .env("PATH", format!("{}/bin:{path}", self.root.display()))
            .env("TMPDIR", self.root.join("tmp"))
            .env_remove("CODETRACER_MOVE_RECORDER_DISABLED");
        command
    }

    fn sui(&self) -> Output {
        self.run_after("", &SUI)
    }

    fn aptos(&self) -> Output {
        self.run_after("", &APTOS)
    }

    /// Where the modules' files are.
    fn modules(&self) -> PathBuf {
        self.kept.join(PACKAGE).join("bytecode")
    }

    /// A link at `place` to a file outside, which can be missing.
    fn link(&self, place: &Path, is_missing: bool) -> Link {
        let target = self.root.join("outside/file");
        if !is_missing {
            fs::write(&target, OUTSIDE).unwrap();
        }
        fs::create_dir_all(place.parent().unwrap()).unwrap();
        symlink(&target, place).unwrap();
        Link {
            place: place.to_path_buf(),
            target: (!is_missing).then(|| OUTSIDE.to_string()),
        }
    }

    fn outside(&self) -> Option<String> {
        let bytes = fs::read(self.root.join("outside/file")).ok()?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// The names the recorder writes under before a file is whole.
    fn partial(&self) -> Vec<PathBuf> {
        walkdir::WalkDir::new(&self.kept)
            .into_iter()
            .map(|entry| entry.unwrap().into_path())
            .filter(|path| {
                let name = path.file_name().unwrap().to_string_lossy();
                name.starts_with(".partial-")
            })
            .collect()
    }
}

struct Link {
    place: PathBuf,
    target: Option<String>,
}

impl Link {
    /// The file outside is what it was, and `place` is a file of its own.
    fn assert_replaced(&self, sb: &Sandbox) {
        assert_eq!(sb.outside(), self.target, "the file outside changed");
        assert!(is_ordinary(&self.place), "{}", self.place.display());
        assert!(sb.partial().is_empty(), "{:?}", sb.partial());
    }
}

fn stderr(run: &Output) -> String {
    String::from_utf8_lossy(&run.stderr).into_owned()
}

/// A run of one tool, and the folder in the kept one that has its marks.
type Tool = (fn(&Sandbox) -> Output, &'static str);
const TOOLS: [Tool; 2] = [(Sandbox::sui, DIGEST), (Sandbox::aptos, "")];

#[test]
fn a_link_in_place_of_the_running_mark_is_replaced() {
    for (run, folder) in TOOLS {
        for is_missing in [false, true] {
            let sb = Sandbox::new(0);
            let mark = sb.kept.join(folder).join(RUNNING);
            let link = sb.link(&mark, is_missing);
            let done = run(&sb);
            assert!(done.status.success(), "{}", stderr(&done));
            assert_eq!(sb.outside(), link.target, "the file outside changed");
            // The tool saw the mark of this run, a file; then it was removed.
            let seen = fs::read_to_string(sb.root.join("seen")).expect("an ordinary mark");
            assert!(seen.contains("\"transaction\""), "{seen}");
            assert!(fs::symlink_metadata(&mark).is_err());
        }
    }
}

#[test]
fn a_link_in_place_of_the_failed_mark_is_replaced() {
    for (run, folder) in TOOLS {
        for is_missing in [false, true] {
            let sb = Sandbox::new(1);
            let mark = sb.kept.join(folder).join(FAILED);
            let link = sb.link(&mark, is_missing);
            assert!(!run(&sb).status.success());
            link.assert_replaced(&sb);
            let text = fs::read_to_string(&mark).unwrap();
            assert!(text.contains("\"transaction\""), "{text}");
        }
    }
}

#[test]
fn a_link_in_place_of_the_identity_is_replaced() {
    for (run, folder) in TOOLS {
        for is_missing in [false, true] {
            let sb = Sandbox::new(0);
            let folder = sb.kept.join(folder);
            let link = sb.link(&folder.join(IDENTITY), is_missing);
            // A run that did not end left the folder.
            fs::write(folder.join(RUNNING), "{}").unwrap();
            let done = run(&sb);
            assert!(done.status.success(), "{}", stderr(&done));
            link.assert_replaced(&sb);
            let text = fs::read_to_string(folder.join(IDENTITY)).unwrap();
            assert!(text.contains("\"transaction\""), "{text}");
        }
    }
}

/// `aptos` writes the trace itself, and there is no link when it does.
#[test]
fn a_link_in_place_of_the_aptos_trace_is_replaced() {
    for is_missing in [false, true] {
        let sb = Sandbox::new(0);
        let link = sb.link(&sb.kept.join("trace.json"), is_missing);
        fs::write(sb.kept.join(RUNNING), "{}").unwrap();
        let done = sb.aptos();
        assert!(done.status.success(), "{}", stderr(&done));
        link.assert_replaced(&sb);
    }
}

/// `sui` writes a folder of files of its own, so a link there ends the run
/// before `sui` starts.
#[test]
fn a_link_in_place_of_a_file_of_sui_is_refused() {
    // The recorder's own names count in the transaction's folder only.
    for name in [
        "trace.json.zst",
        "0x2/bytecode/coin.mvb",
        "0x2",
        "0x2/replay.json",
        "0x2/trace.json.failed",
    ] {
        for is_missing in [false, true] {
            let sb = Sandbox::new(0);
            let link = sb.link(&sb.kept.join(DIGEST).join(name), is_missing);
            fs::write(sb.kept.join(DIGEST).join(RUNNING), "{}").unwrap();
            let done = sb.sui();
            assert!(!done.status.success());
            assert!(
                stderr(&done).contains("is behind a link"),
                "{}",
                stderr(&done)
            );
            assert_eq!(sb.outside(), link.target, "the file outside changed");
            assert!(!sb.root.join("seen").exists(), "sui was started");
        }
    }
}

/// The files of a module are fetched again when they are missing, as they
/// are behind a link that leads nowhere.
#[test]
fn a_link_in_place_of_a_downloaded_module_is_replaced() {
    let sb = Sandbox::new(0);
    assert!(sb.aptos().status.success());
    let module = sb.modules().join("chain_id.mv");
    fs::remove_file(&module).unwrap();
    let link = sb.link(&module, true);
    let done = sb.aptos();
    assert!(done.status.success(), "{}", stderr(&done));
    link.assert_replaced(&sb);
    assert_eq!(fs::read(&module).unwrap(), BYTECODE);
}

#[test]
fn a_link_in_place_of_a_disassembly_is_replaced() {
    let sb = Sandbox::new(0);
    assert!(sb.aptos().status.success());
    let masm = sb.modules().join("chain_id.mv.masm");
    let text = fs::read(&masm).unwrap();
    fs::remove_file(&masm).unwrap();
    let link = sb.link(&masm, true);
    let done = sb.aptos();
    assert!(done.status.success(), "{}", stderr(&done));
    link.assert_replaced(&sb);
    assert_eq!(fs::read(&masm).unwrap(), text);
}

/// A module that is there is not fetched again, and the disassembler does
/// not get one a link leads to.
#[test]
fn a_module_behind_a_link_is_not_disassembled() {
    let sb = Sandbox::new(0);
    assert!(sb.aptos().status.success());
    let module = sb.modules().join("chain_id.mv");
    let masm = sb.modules().join("chain_id.mv.masm");
    fs::remove_file(&module).unwrap();
    fs::remove_file(&masm).unwrap();
    let link = sb.link(&module, false);
    let done = sb.aptos();
    assert!(!done.status.success());
    let message = "chain_id.mv is not used: it is behind a link";
    assert!(stderr(&done).contains(message), "{}", stderr(&done));
    assert_eq!(sb.outside(), link.target);
    assert!(module.is_symlink());
    assert!(fs::symlink_metadata(&masm).is_err());
}

/// The trace is gone, so the run is made again and its files are replaced.
#[test]
fn a_replaced_identity_keeps_its_rights() {
    for (run, folder) in TOOLS {
        let sb = Sandbox::new(0);
        assert!(run(&sb).status.success());
        let folder = sb.kept.join(folder);
        let identity = folder.join(IDENTITY);
        fs::set_permissions(&identity, fs::Permissions::from_mode(0o600)).unwrap();
        let before = fs::metadata(&identity).unwrap();
        for trace in ["trace.json", "trace.json.zst"] {
            let _ = fs::remove_file(folder.join(trace));
        }
        let done = run(&sb);
        assert!(done.status.success(), "{}", stderr(&done));
        let after = fs::symlink_metadata(&identity).unwrap();
        assert_eq!(after.permissions().mode() & 0o777, 0o600);
        // CONTROL: it was written again.
        assert!(after.modified().unwrap() > before.modified().unwrap());
    }
}

/// A folder holds the identity of a finished run, and the next run is ended
/// while its tool writes the trace. The one after that replays again.
#[test]
fn a_run_ended_in_its_replay_is_not_taken_for_a_finished_one() {
    for (args, folder, tool, trace) in [
        (SUI, DIGEST, "sui", "trace.json.zst"),
        (APTOS, "", "aptos", "trace.json"),
    ] {
        let sb = Sandbox::new(0);
        assert!(sb.run_after("", &args).status.success());
        let trace = sb.kept.join(folder).join(trace);
        let whole = fs::read(&trace).unwrap();
        fs::remove_file(&trace).unwrap();
        let root = sb.root.display();
        // The tool writes half a trace and waits, half a minute at most.
        sb.before_the_replay(
            tool,
            &format!(
                "echo replay >> '{root}/replays'\n\
                 if [ ! -e '{root}/ready' ]; then\n\
                   echo half > '{}'; : > '{root}/ready'; n=0\n\
                   while [ ! -e '{root}/go' ] && [ $n -lt 300 ]; do sleep 0.1; n=$((n + 1)); done\n\
                   : > '{root}/gone'; exit 1\n\
                 fi",
                trace.display()
            ),
        );
        let mut recorder = sb.command("", &args);
        let recorder = recorder.stdout(Stdio::null()).stderr(Stdio::null());
        let mut recorder = recorder.spawn().expect("run the recorder");
        let is_ready = || sb.root.join("ready").exists();
        wait_until("the tool was not started", || {
            is_ready() || recorder.try_wait().unwrap().is_some()
        });
        recorder.kill().unwrap();
        let ended = recorder.wait().unwrap();
        fs::write(sb.root.join("go"), "").unwrap();
        assert!(is_ready(), "the recorder ended by itself: {ended}");
        wait_until("the tool did not end", || sb.root.join("gone").exists());
        assert_eq!(ended.code(), None, "the recorder ended by itself");
        // CONTROL: this is what a finished run has, but for the mark.
        assert_eq!(fs::read_to_string(&trace).unwrap(), "half\n");
        assert!(is_ordinary(&sb.kept.join(folder).join(IDENTITY)));

        let done = sb.run_after("", &args);
        assert!(done.status.success(), "{}", stderr(&done));
        let replays = fs::read_to_string(sb.root.join("replays")).unwrap();
        assert_eq!(replays.lines().count(), 2);
        assert!(fs::read(&trace).unwrap() == whole);
    }
}

/// A run ends while another transaction's has put its mark into the folder.
/// That mark stays, so the folder is not taken for a finished one.
#[test]
fn a_run_removes_its_own_mark_only() {
    for (run, folder, tool) in [(TOOLS[0].0, DIGEST, "sui"), (TOOLS[1].0, "", "aptos")] {
        let sb = Sandbox::new(0);
        let mark = sb.kept.join(folder).join(RUNNING);
        let other = r#"{"network":"another","transaction":"7","version":"7"}"#;
        let root = sb.root.display();
        sb.before_the_replay(
            tool,
            &format!(
                "echo replay >> '{root}/replays'\n\
                 if [ ! -e '{root}/other' ]; then\n\
                   : > '{root}/other'; printf %s '{other}' > '{}'\n\
                 fi",
                mark.display()
            ),
        );
        let done = run(&sb);
        assert!(done.status.success(), "{}", stderr(&done));
        assert_eq!(fs::read_to_string(&mark).expect("the mark"), other);

        let done = run(&sb);
        assert!(done.status.success(), "{}", stderr(&done));
        let replays = fs::read_to_string(sb.root.join("replays")).unwrap();
        assert_eq!(replays.lines().count(), 2);
        assert!(fs::symlink_metadata(&mark).is_err());
    }
}

/// A new Aptos replay makes its module folders itself.
#[test]
fn a_linked_module_folder_goes_before_a_new_replay() {
    for is_missing in [false, true] {
        let sb = Sandbox::new(0);
        let target = sb.root.join("outside/modules");
        if !is_missing {
            fs::create_dir(&target).unwrap();
            fs::write(target.join("own"), OUTSIDE).unwrap();
        }
        symlink(&target, sb.kept.join(PACKAGE)).unwrap();
        fs::write(sb.kept.join(RUNNING), "{}").unwrap();
        let done = sb.aptos();
        assert!(done.status.success(), "{}", stderr(&done));
        assert!(!sb.kept.join(PACKAGE).is_symlink());
        assert!(is_ordinary(&sb.modules().join("chain_id.mv")));
        if is_missing {
            assert!(fs::symlink_metadata(&target).is_err());
        } else {
            let left = fs::read_dir(&target)
                .unwrap()
                .map(|e| e.unwrap().file_name());
            assert_eq!(left.collect::<Vec<_>>(), ["own"]);
        }
    }
}

/// A control, not two writing at once: while one run has its tool running,
/// another one begins and ends in the
/// same folder.
#[test]
fn a_run_within_a_run_leaves_whole_files() {
    for (tool, folder, args) in [
        ("sui", DIGEST, format!("replay --digest {DIGEST}")),
        ("aptos", "", "aptos-replay --txn-version 42".to_string()),
    ] {
        let sb = Sandbox::new(0);
        let root = sb.root.display();
        sb.before_the_replay(
            tool,
            &format!(
                "if [ ! -e '{root}/inner' ]; then\n\
                   : > '{root}/inner'\n\
                   '{}' {args} --replay-dir '{}' --out-dir '{root}/out-inner' >&2\n\
                 fi",
                env!("CARGO_BIN_EXE_codetracer-move-recorder"),
                sb.kept.display()
            ),
        );
        let args: Vec<&str> = args.split(' ').collect();
        let done = sb.run_after("", &args);
        assert!(done.status.success(), "{}", stderr(&done));
        for out in ["out", "out-inner"] {
            let mut names = fs::read_dir(sb.root.join(out)).unwrap();
            assert!(names.any(|e| e.unwrap().path().extension().is_some_and(|e| e == "ct")));
        }
        let folder = sb.kept.join(folder);
        let text = fs::read_to_string(folder.join(IDENTITY)).unwrap();
        assert!(text.ends_with('}'), "{text}");
        for mark in [RUNNING, FAILED] {
            assert!(fs::symlink_metadata(folder.join(mark)).is_err());
        }
        assert!(sb.partial().is_empty(), "{:?}", sb.partial());
    }
}

/// Nothing is written into a folder a link leads to.
#[test]
fn a_folder_that_is_a_link_is_refused() {
    let sb = Sandbox::new(0);
    let outside = sb.root.join("outside");
    symlink(&outside, sb.kept.join(DIGEST)).unwrap();
    let done = sb.sui();
    assert!(!done.status.success());
    assert!(stderr(&done).contains("link"), "{}", stderr(&done));
    assert!(fs::read_dir(&outside).unwrap().next().is_none());

    for folder in [PACKAGE, &format!("{PACKAGE}/bytecode")] {
        let sb = Sandbox::new(0);
        assert!(sb.aptos().status.success());
        let moved = sb.root.join("outside/moved");
        fs::remove_file(sb.modules().join("chain_id.mv")).unwrap();
        fs::rename(sb.kept.join(folder), &moved).unwrap();
        symlink(&moved, sb.kept.join(folder)).unwrap();
        let names = || -> Vec<PathBuf> {
            let all = walkdir::WalkDir::new(&moved).sort_by_file_name();
            all.into_iter().map(|e| e.unwrap().into_path()).collect()
        };
        let before = names();
        let done = sb.aptos();
        assert!(!done.status.success(), "{folder}");
        assert!(stderr(&done).contains("is a link"), "{}", stderr(&done));
        assert_eq!(names(), before);
    }
}

/// The system ends the recorder in the middle of a file: what has the
/// file's name is a whole file or nothing.
#[test]
fn a_run_cut_short_leaves_no_part_of_a_file_under_its_name() {
    let sb = Sandbox::new(0);
    assert!(sb.aptos().status.success());
    let module = sb.modules().join("chain_id.mv");
    fs::remove_file(&module).unwrap();
    let mut long = BYTECODE.to_vec();
    long.resize(100_000, 7);
    sb.answer(&long);
    let limit = "ulimit -c 0; ulimit -f 8";
    let cut = sb.run_after(limit, &["aptos-replay", "--txn-version", "42"]);
    assert!(!cut.status.success());
    let found = fs::symlink_metadata(&module);
    assert!(found.is_err(), "{} bytes", found.unwrap().len());
    // CONTROL: the file was begun.
    let part = sb.partial();
    assert!(
        part.len() == 1 || stderr(&cut).contains("Failed to write"),
        "{part:?} {}",
        stderr(&cut)
    );
    assert!(
        part.iter()
            .all(|p| fs::metadata(p).unwrap().len() < 100_000)
    );

    // The next run takes the module as missing.
    let done = sb.aptos();
    assert!(done.status.success(), "{}", stderr(&done));
    assert_eq!(fs::read(&module).unwrap(), long);
}

/// Names and addresses in the trace become paths and requests, so they are
/// checked before the first of either.
#[test]
fn a_module_in_the_trace_has_a_move_name_and_address() {
    let plain = format!("\"address\":\"{}\",\"name\":\"chain_id\"", &PACKAGE[2..]);
    for (address, name) in [
        (PACKAGE, "../chain_id"),
        (PACKAGE, "../../../outside/chain_id"),
        (PACKAGE, "a/chain_id"),
        (PACKAGE, "a:chain_id"),
        ("0x../outside", "chain_id"),
    ] {
        let sb = Sandbox::new(0);
        sb.script("curl", &format!("touch '{}/asked'\n", sb.root.display()));
        let trace = sb.root.join("trace.json");
        let text = fs::read_to_string(&trace).unwrap();
        assert!(text.contains(&plain), "the trace names chain_id");
        let module = format!("\"address\":\"{address}\",\"name\":\"{name}\"");
        fs::write(&trace, text.replace(&plain, &module)).unwrap();
        let done = sb.aptos();
        assert!(!done.status.success());
        let error = stderr(&done);
        assert!(error.contains("is no Move"), "{error}");
        assert!(!sb.root.join("asked").exists(), "a module was asked for");
        assert!(!sb.kept.join(PACKAGE).exists());
        assert_eq!(fs::read_dir(sb.root.join("outside")).unwrap().count(), 0);
    }
}
