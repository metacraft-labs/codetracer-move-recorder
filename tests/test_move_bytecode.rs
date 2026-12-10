//! The compiled-module reader against the Sui toolchain's own disassembler.
//!
//! A fixture package is built with `sui move build`, which writes
//! the package's compiled modules and its dependencies' (the Move stdlib
//! and the Sui framework) under `build/<pkg>/bytecode_modules/`.  For every
//! one of them, the visibility, `entry` and `native` the reader finds for
//! each function must be what `sui move disassemble` prints in the
//! function's header, and the module's identity must be its file's.

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use codetracer_move_recorder::move_bytecode::{Visibility, read_module};
use common::prerequisites::require_sui;

fn build_fixture(package: &str) -> tempfile::TempDir {
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("test-programs/move")
        .join(package);
    let tmp = tempfile::TempDir::new().expect("tempdir");
    std::fs::copy(src.join("Move.toml"), tmp.path().join("Move.toml")).expect("copy Move.toml");
    std::fs::create_dir(tmp.path().join("sources")).expect("sources dir");
    for entry in std::fs::read_dir(src.join("sources")).expect("sources") {
        let path = entry.expect("entry").path();
        std::fs::copy(
            &path,
            tmp.path().join("sources").join(path.file_name().unwrap()),
        )
        .expect("copy source");
    }
    let output = Command::new("sui")
        // Not `--test`: the disassembler refuses the unpublishable header
        // a test build carries.
        .args(["move", "build"])
        .current_dir(tmp.path())
        .output()
        .expect("spawn sui");
    assert!(
        output.status.success(),
        "sui move build: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    tmp
}

/// `(visibility, entry, native)` per function, from the header lines of
/// `sui move disassemble`: `[entry ][native ][public |public(friend) ]name(`
/// or `name<`.
fn disassembled(mv: &Path, scratch: &Path) -> BTreeMap<String, (Visibility, bool, bool)> {
    // The disassembler looks the module up in the package around its path,
    // so give it a copy outside any package.
    let copy = scratch.join(mv.file_name().expect("file name"));
    std::fs::copy(mv, &copy).expect("copy module");
    let output = Command::new("sui")
        .args(["move", "disassemble"])
        .arg(&copy)
        .current_dir(scratch)
        .output()
        .expect("spawn sui move disassemble");
    assert!(
        output.status.success(),
        "disassemble {}: {}: {}{}",
        mv.display(),
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8_lossy(&output.stdout);
    let mut out = BTreeMap::new();
    for line in text.lines() {
        let mut rest = line;
        let mut take = |word: &str| {
            let found = rest.starts_with(word);
            if found {
                rest = &rest[word.len()..];
            }
            found
        };
        let entry = take("entry ");
        let native = take("native ");
        let visibility = if take("public(friend) ") {
            Visibility::Friend
        } else if take("public ") {
            Visibility::Public
        } else {
            Visibility::Private
        };
        let name: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        let after = rest[name.len()..].chars().next();
        if name.is_empty()
            || !matches!(after, Some('(') | Some('<'))
            || line.starts_with(char::is_whitespace)
        {
            continue;
        }
        out.insert(name, (visibility, entry, native));
    }
    out
}

#[test]
fn compiled_module_attributes_match_the_sui_disassembler() {
    require_sui("compiled_module_attributes_match_the_sui_disassembler");
    let built = build_fixture("friend_visibility");
    let scratch = tempfile::TempDir::new().expect("tempdir");
    let mut modules = 0;
    let mut functions = 0;
    let mut addresses = BTreeMap::new();
    for entry in walkdir::WalkDir::new(
        built
            .path()
            .join("build/friend_visibility/bytecode_modules"),
    ) {
        let path = entry.expect("entry").into_path();
        if path.extension().is_none_or(|e| e != "mv") {
            continue;
        }
        let module = read_module(&std::fs::read(&path).expect("read module"))
            .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        assert_eq!(
            module.name,
            path.file_stem().unwrap().to_string_lossy(),
            "{}",
            path.display()
        );
        *addresses
            .entry(module.address.trim_start_matches('0').to_string())
            .or_insert(0) += 1;
        let read: BTreeMap<String, (Visibility, bool, bool)> = module
            .functions
            .iter()
            .map(|(n, a)| (n.clone(), (a.visibility, a.is_entry, a.is_native)))
            .collect();
        assert_eq!(
            read,
            disassembled(&path, scratch.path()),
            "{}",
            path.display()
        );
        modules += 1;
        functions += read.len();
    }
    // The package's two modules at 0x0, the stdlib at 0x1, the framework
    // at 0x2: every module of each, and every function of every module.
    assert_eq!(addresses.get(""), Some(&2), "{addresses:?}");
    assert!(addresses.get("1").is_some_and(|&n| n > 10), "{addresses:?}");
    assert!(addresses.get("2").is_some_and(|&n| n > 50), "{addresses:?}");
    assert!(
        modules > 60 && functions > 1000,
        "{modules} modules, {functions} functions"
    );
}

#[test]
fn a_module_that_is_not_move_bytecode_is_rejected() {
    assert!(read_module(b"").is_err());
    assert!(read_module(b"\x7fELF\x02\x01\x01\x00").is_err());
    // A valid header whose function-definition table is cut short.
    let mut truncated = vec![0xA1, 0x1C, 0xEB, 0x0B, 7, 0, 0, 0];
    truncated.extend([1, 0x0C, 0, 9]); // one table: function defs, 9 bytes
    truncated.extend([0, 1, 0, 0]); // handle 0, public, no flags, no acquires
    assert!(read_module(&truncated).is_err());
}
