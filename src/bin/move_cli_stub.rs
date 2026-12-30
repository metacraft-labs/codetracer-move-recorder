//! Test stand-in for a Move toolchain CLI.
//!
//! `record <file.move>` always runs `<cli> move test --trace --path <pkg>`.
//! The CLI tests plant the traces themselves, so this program only has to
//! succeed.  It is a real executable so the same tests run on Windows,
//! where a `#!/bin/sh` file without an extension cannot be started.

fn main() {
    std::process::exit(0);
}
