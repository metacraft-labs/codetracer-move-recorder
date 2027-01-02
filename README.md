# codetracer-move-recorder

A recorder of Move smart-contract executions (Sui and Aptos) that produces
[CodeTracer](https://codetracer.com)-compatible trace bundles.

## CodeTracer

[CodeTracer](https://github.com/metacraft-labs/CodeTracer) is a time-traveling
debugger for compiled and interpreted languages.

### Overview

`codetracer-move-recorder` consumes Move execution data from two sources and
emits a CodeTracer CTFS multi-stream trace bundle:

* **Sui** — `sui replay --trace` / `sui move test --trace-execution` produce a
  rich [Move trace format v3](https://github.com/MystenLabs/sui/blob/main/external-crates/move/crates/move-trace-format)
  NDJSON file (per-instruction `OpenFrame` / `CloseFrame` / `Effect` records,
  full parameter values, stack snapshots).
* **Aptos** — `aptos move replay --trace`, from the CodeTracer build of the
  Aptos CLI ([metacraft-labs/aptos-core](https://github.com/metacraft-labs/aptos-core),
  branch `codetracer/value-tracing-aptos-node-v1.49.8`), writes the same Move trace format v3
  NDJSON with typed values. On-chain Aptos modules carry no source map, so
  the recorder fetches each executed module's bytecode at the transaction's
  version and steps on its `aptos move disassemble` text. The stock CLI's
  `MOVE_VM_TRACE` CSV (function + pc, no values) is still accepted by
  `aptos_adapter::convert_aptos_trace`.

### Building

```bash
cargo build --locked
```

### Usage

Convert a Sui Move trace file (NDJSON, optionally zstd-compressed) into a
CodeTracer CTFS bundle:

```bash
codetracer-move-recorder record <trace-file> --out-dir <dir>
```

Replay an on-chain Sui transaction (requires the `sui` CLI in `$PATH`):

```bash
codetracer-move-recorder replay --digest <DIGEST> --out-dir <dir>
```

`--replay-dir <dir>` keeps `sui replay`'s artifacts under
`<dir>/<DIGEST>/`, with `replay.json` naming the network and transaction
they belong to; a later run for the same digest converts them without
replaying again and refuses them for another network. A run that was
interrupted or failed leaves a mark there, and the next run replays again.
The recorder writes each of its files there under a new name and then renames
it, so an interrupted run leaves no half-written one, at most a `.partial-…`
file. Where the recorder writes one of its files, a link in its place is
replaced and not followed, and a file there keeps its access rights (on
Unix). In a complete folder nothing is written for a file that is there, and
a link to one stays and is refused. A link where `sui replay` is to write
ends the run, as does one in place of a folder the recorder is to write in;
a new Aptos replay first removes linked module folders and makes its own.

A recording carries the text of every file its steps stand on, and of every
listing (see below), in
`<out-dir>/files/`, under the name CodeTracer looks it up by (an absolute
path with its root dropped, a disassembly by its name in the replay folder),
so the folder opens on another computer.

The text of a package's source is taken only from a `.move` file, links
followed, in the package's project: the nearest folder above it with a
`.git`, else with a `Move.toml`, else the package's own. The home folder and
those above it are no project. The source you name yourself can be anywhere,
and is used wherever the debug info names it too.
A replayed transaction's texts are the `.mvb`, `.masm` and `.move` files in
its replay folder, and none behind a link; sources you put there go into the
recording too. Debug info and traces are read from the same folders. A file
that is not used is named in a warning, and the recording doesn't list it.

A function the recording has no source positions for steps through the
instructions its trace shows, one step per instruction, on
`files/listings/<package>/<module>.listing`; the run says on stderr how many
modules that applies to. A native function, which runs no instructions, has
no steps. A function that runs no instruction of its own steps on its `fun`
header, and every value it records stands on that one step, also those
recorded after a call it makes.

`--source-dir <dir>` places steps on your own Move sources. A module's
source is used only when its compiled module (`build/<pkg>/bytecode_modules/
<module>.mv`, disassembled with `sui move disassemble`) has the same
disassembly as the bytecode that ran (functions, signatures, structs,
constants and the instruction at every position; addresses and local names
aside), and when the source file is still the text it was built from, so a
first publish (built at `0x0`) and an upgrade match, and edited or other
versions' sources do not. Every other module stays on its
disassembly, and the recorder names the modules it could not match. When
two local modules match, neither is used and both are named.

Replay an on-chain Aptos transaction (requires an Aptos CLI with
`move replay --trace`, as `aptos` on `$PATH` or given with `--aptos-cli`):

```bash
codetracer-move-recorder aptos-replay --txn-version <VERSION> --network mainnet \
  [--aptos-cli <path>] [--replay-dir <dir>] --out-dir <dir>
```

The bundle names each module's disassembly relative to the replay directory
(`0x<address>/bytecode/<module>.mv.masm`); keep it with `--replay-dir`, which
also records `replay.json` (network, version) and refuses another network or
version; a folder with artifacts but no `replay.json` is refused and left
alone. A trace left by a failed replay is not reused; pass
`--convert-divergent-trace` to convert that trace of the same version on
purpose. The
public fullnodes rate-limit anonymous clients; `--node-api-key` (or
`APTOS_NODE_API_KEY`) lifts the limit.

The recorder always writes traces in the canonical CodeTracer CTFS multi-stream
format. There is no `--format` flag — see "Converting traces" below for
human-readable output.

#### Converting traces to JSON / text

The recorder is CTFS-only. To convert a recorded `.ct` bundle to a
human-readable form, use `ct print` from
[`codetracer-trace-format-nim`](https://github.com/metacraft-labs/codetracer-trace-format-nim):

```bash
ct-print --json <recording-dir>/<program>.ct
```

`ct-print` accepts `--json`, `--json-events`, `--summary`, and `--follow`
modes; see its `--help` for details. This conversion path is the canonical
way to produce textual oracles for golden-snapshot tests, debugging, and
interop with non-CodeTracer tools.

### Architecture

The recorder is organized into the following modules:

* `converter.rs` — Sui Move trace v3 NDJSON → CodeTracer event conversion
* `aptos_adapter.rs` — stock Aptos `MOVE_VM_TRACE` CSV + `--profile-gas` JSON → CodeTracer
* `replay.rs` — Sui `sui replay --trace` orchestration
* `aptos_replay.rs` — Aptos `aptos move replay --trace` orchestration (module
  bytecode fetch + disassembly)
* `move_debug_info.rs` — per-pc lines and local names from Sui debug info and
  Aptos disassembly
* `move_types.rs` — Sui Move trace v3 schema types
* `project_files.rs` — the files whose text a recording may carry
* `source_map.rs` / `source_lookup.rs` — Move source-map + filesystem source discovery

### Examples

See [`examples/`](./examples/README.md) for small Move programs you can
record with `ct record` and replay in the CodeTracer GUI, including a
walkthrough that demonstrates column-aware step-over on multi-statement
lines.

### Testing

Run the test suite inside the Nix dev shell (`nix develop`):

```bash
just test     # builds ct-print, runs cargo test, then verify-cli-convention-no-silent-skip.sh
```

The tests need two tools from outside this crate, and **fail** (they do not
skip) when either is missing, so a green run always means the checks ran:

- **`ct-print`**, the `.ct` container inspector from the
  [`codetracer-trace-format-nim`](https://github.com/metacraft-labs/codetracer-trace-format-nim)
  repository. The tests expect it at `../codetracer-trace-format-nim/ct-print`,
  so check that repository out next to this one. `just test` and
  `repro test` build it;
  to build it on its own, run `just build-ct-print` here, or
  `nimble buildCtPrint` in that checkout. A bare `cargo test` does not build it.
- **`sui`**, which `tests/test_sui_integration.rs` and
  `tests/test_column_aware.rs` use to compile the Move test packages and
  capture real `sui move test --trace` runs. The dev shell provides it.

`tests/test_aptos.rs` covers the Aptos data adapters, REST API parsing and
trace merging without requiring the `aptos` CLI.

### Environment variables

The recorder respects the standard CodeTracer recorder env-var contract:
each recorder reads `CODETRACER_<RECORDER>_*` variables, and an explicit CLI
flag always takes precedence over its environment fallback:

| Variable                              | CLI equivalent | Description                                                                                  |
|---------------------------------------|----------------|----------------------------------------------------------------------------------------------|
| `CODETRACER_MOVE_RECORDER_OUT_DIR`    | `--out-dir`    | Fallback output directory when `--out-dir` is omitted. The CLI flag always wins.             |
| `CODETRACER_MOVE_RECORDER_DISABLED`   | —              | Set to `1` or `true` to run the recorder in pass-through mode (no trace artefacts written).  |
| `CODETRACER_MOVE_RECORDER_LOG_LEVEL`  | —              | Recorder log verbosity (advisory; the Move recorder currently logs to stderr unconditionally).|

### Contributing

Pull requests welcome.

### License

Apache 2.0.
