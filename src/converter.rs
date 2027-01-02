//! Convert Move trace events into CodeTracer trace format.
//!
//! Reads NDJSON trace data (version 3), walks the trace events, and
//! emits CodeTracer steps, calls, returns, and variable records.

use std::collections::HashMap;
use std::path::Path;

use codetracer_trace_types::{EventLogKind, Line, NONE_VALUE, TypeId, TypeKind, ValueRecord};
use codetracer_trace_writer_nim::trace_writer::TraceWriter;
use codetracer_trace_writer_nim::{NimTraceWriter, TraceEventsFileFormat, create_trace_writer};
use eyre::{Result, eyre};

use crate::move_debug_info::{DebugInfo, FunctionDebugInfo, normalize_address};
use crate::move_types::{
    Effect, ExternalEffect, Location, RootLocation, SerializableMoveValue, TraceEvent, TraceValue,
    VersionHeader,
};
use crate::project_files::{self, NotTaken, Project, shown};
use crate::source_map::SourceMapResolver;

/// The on-disk container produced by the recorder is always the canonical
/// multi-stream CTFS bundle.  Pre-2026-05-08 the recorder accepted a
/// `TraceEventsFileFormat` parameter and the CLI exposed a `--format` flag;
/// the CodeTracer recorder CLI convention now requires every recorder to
/// write CTFS and nothing else, and to expose no `--format` flag.
const TRACE_FORMAT: TraceEventsFileFormat = TraceEventsFileFormat::Ctfs;

/// Compile-time configuration for the trace converter.
///
/// Most converter behaviour is fixed by the Move v3 trace format spec.
/// The handful of knobs that vary between call sites — surfaced here
/// rather than as a flag on every entrypoint — control output
/// enrichments that should fire for the end-user `ct record` flow but
/// not for low-level snapshot tests that pin the exact event stream
/// shape (see `tests/test_full_coverage.rs`).
#[derive(Debug, Clone, Copy, Default)]
pub struct ConverterOptions {
    /// Emit a `MoveTestEntry` `TraceLogEvent` for the toplevel
    /// function so the GUI event-log pane has at least one row even
    /// when the traced test performs no `sui::event::emit` /
    /// abort / visibility-tagged calls.  Required for the
    /// `ct record path/to/foo.move` flow (so the
    /// `move_example.spec.ts` event-log Playwright test surfaces a
    /// non-zero footer count); disabled for snapshot tests that
    /// enumerate every event in the resulting `.ct` container and
    /// expect `io_events == 0` for non-event-emitting fixtures.
    pub emit_test_entry_event: bool,

    /// Consult the package's `build/<pkg>/debug_info/<Module>.json`
    /// sidecar to recover per-bytecode-PC source line numbers when
    /// the explicit `SourceMapResolver` doesn't carry an entry for
    /// the current `(module, pc)` pair.
    ///
    /// Enabled by the `ct record path/to/foo.move` flow so the GUI
    /// surfaces meaningful per-source-line steps without the user
    /// having to hand-build a source map.  Disabled by default so
    /// the recorder's snapshot tests in `tests/test_full_coverage.rs`
    /// — which run against the same fixtures with
    /// `SourceMapResolver::empty()` and expect exactly one step (the
    /// synthetic entry) — keep passing without per-test plumbing.
    pub resolve_pc_lines_from_debug_info: bool,

    /// The chain whose transaction the trace records, which decides how
    /// framework calls are recognised (event emission, transaction
    /// phases) and how functions are named.  `None` detects it from the
    /// trace: an Aptos transaction opens with
    /// `0x1::transaction_validation`, a Sui one never does.
    pub chain: Option<MoveChain>,

    /// The primary source path only names the recording (a replay, whose
    /// texts come with its debug info): it is not read from disk, so a file
    /// of that name in the working directory is never carried.
    pub primary_names_no_file: bool,

    /// Nobody named the primary source path: it was made from the trace
    /// file's name.  The text of such a file is taken only from the trace's
    /// project ([`crate::project_files`]).
    pub primary_is_derived: bool,
}

/// The path of what a recording has no file for: its source is not used, and
/// no listing stands for it. No system has a file with such a path, and it
/// gives no name below `files/` ([`recording_file_name`]).
const NO_SOURCE: &str = "source-not-used.move/..";

/// The chain a Move trace was recorded on.  Both write the same
/// move-trace-format NDJSON, but their frameworks differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveChain {
    /// Sui: events are `0x2::event::emit`; a transaction is a programmable
    /// transaction block whose commands are the top-level frames.
    Sui,
    /// Aptos: events are written by the natives
    /// `0x1::event::write_module_event_to_store` (module events) and
    /// `0x1::event::write_to_event_store` (handle events); a transaction
    /// runs a prologue, its payload and an epilogue as top-level frames.
    Aptos,
}

// The library-default is *off* so existing callers (the recorder's own
// unit / golden-snapshot tests) keep their exact event-stream pin
// without per-test plumbing.  The CLI's `record` subcommand opts in via
// `with_test_entry_event` when it drives the full `move test --trace`
// pipeline.  See `ConverterOptions` doc-comment for the per-field
// rationale.

impl ConverterOptions {
    /// Enable the `MoveTestEntry` baseline event for the toplevel
    /// function.  Used by the `ct record path/to/foo.move` flow so
    /// the GUI event-log pane has at least one row to display even
    /// for the simplest unit tests.
    pub fn with_test_entry_event(mut self) -> Self {
        self.emit_test_entry_event = true;
        self
    }

    /// Enable per-PC source-line resolution from the package's
    /// `build/<pkg>/debug_info/<Module>.json` sidecar.  The
    /// `ct record path/to/foo.move` flow turns this on so the GUI
    /// step navigator can move between actual source lines without
    /// requiring the caller to hand-build a `SourceMapResolver`.
    pub fn with_debug_info_source_lines(mut self) -> Self {
        self.resolve_pc_lines_from_debug_info = true;
        self
    }

    /// Convenience: turn on every enrichment the `ct record` flow
    /// relies on.  New options that map to "the recorder-driven
    /// pipeline" should be added here so the CLI keeps opting in to
    /// the full set without a per-flag enumeration.
    pub fn for_ct_record_flow(self) -> Self {
        self.with_test_entry_event().with_debug_info_source_lines()
    }

    /// Fix the chain instead of detecting it from the trace.
    pub fn with_chain(mut self, chain: MoveChain) -> Self {
        self.chain = Some(chain);
        self
    }
}

/// Convert Move NDJSON trace data into a CodeTracer CTFS trace bundle.
///
/// `trace_data` must be decompressed NDJSON (one JSON object per line).
/// The first line must be a `{"version":3}` header.
///
/// The output format is fixed to CTFS: the CodeTracer recorder CLI
/// convention requires recorders to write CTFS only.  Use
/// `ct print` (from `codetracer-trace-format-nim`) for human-readable
/// conversion of the produced bundle.
pub fn convert_trace(
    trace_data: &[u8],
    source_map: &SourceMapResolver,
    source_path: &Path,
    out_dir: &Path,
) -> Result<()> {
    convert_trace_with_options(
        trace_data,
        source_map,
        source_path,
        out_dir,
        ConverterOptions::default(),
    )
}

/// Like `convert_trace` but lets the caller customise the conversion
/// via `ConverterOptions`.  Used by the CLI's `record` subcommand to
/// opt in to the `MoveTestEntry` baseline event the GUI event-log
/// pane depends on (see `ConverterOptions::with_test_entry_event`).
pub fn convert_trace_with_options(
    trace_data: &[u8],
    source_map: &SourceMapResolver,
    source_path: &Path,
    out_dir: &Path,
    options: ConverterOptions,
) -> Result<()> {
    let primary = Primary::read(source_path, &options);
    write_bundle(primary.program(source_path), out_dir, None, |writer| {
        let debug_info = package_debug_info(source_path, &options);
        convert_events(trace_data, source_map, primary, writer, options, debug_info)
    })
}

/// Convert a trace whose debug info the caller has already loaded — the
/// on-chain path, where it comes from a `sui replay` output directory
/// rather than from a package `build/` tree next to `source_path`.
/// Per-PC lines are always resolved from `debug_info`.
///
/// `recording_id` pins the container's recording id (a UUID); `None` lets the
/// writer mint a fresh one, which makes two conversions of the same trace
/// differ in those bytes.
pub fn convert_trace_with_debug_info(
    trace_data: &[u8],
    source_path: &Path,
    debug_info: DebugInfo,
    out_dir: &Path,
    options: ConverterOptions,
    recording_id: Option<&str>,
) -> Result<()> {
    let options = options.with_debug_info_source_lines();
    let primary = Primary::read(source_path, &options);
    let program = primary.program(source_path);
    write_bundle(program, out_dir, recording_id, |writer| {
        convert_events(
            trace_data,
            &SourceMapResolver::empty(),
            primary,
            writer,
            options,
            debug_info,
        )
    })
}

/// Open a CTFS writer for `out_dir`, let `convert` feed it, and finish
/// the bundle.
fn write_bundle(
    source_path: &Path,
    out_dir: &Path,
    recording_id: Option<&str>,
    convert: impl FnOnce(&mut dyn TraceWriter) -> Result<Vec<CarriedText>>,
) -> Result<()> {
    check_recording_files_replaceable(out_dir)?;
    // -- 1. Create trace writer ------------------------------------------------
    let program_name = if source_path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("move"))
        && source_path.is_file()
    {
        source_path
            .canonicalize()
            .unwrap_or_else(|_| source_path.to_path_buf())
            .to_string_lossy()
            .to_string()
    } else {
        source_path
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "move_program".to_string())
    };

    let mut writer: Box<dyn TraceWriter> = match recording_id {
        None => create_trace_writer(&program_name, &[], TRACE_FORMAT),
        Some(id) => {
            let mut nim = NimTraceWriter::new(&program_name, &[], TRACE_FORMAT);
            nim.set_recording_id(id)
                .map_err(|e| eyre!("the writer refused recording id {id}: {e}"))?;
            Box::new(nim)
        }
    };

    // -- 2. Set up output files ------------------------------------------------
    std::fs::create_dir_all(out_dir).map_err(|e| eyre!("cannot create output dir: {e}"))?;

    // CTFS multi-stream container — `db-backend` infers the format
    // from the `.bin` extension.  No JSON / legacy-binary alternative
    // is exposed.
    let events_path = out_dir.join("trace.bin");

    TraceWriter::begin_writing_trace_events(&mut *writer, &events_path)
        .map_err(|e| eyre!("{e}"))?;

    // -- 3. Convert events into writer ----------------------------------------
    let texts = convert(&mut *writer)?;

    // -- 4. Finish writing ----------------------------------------------------
    TraceWriter::finish_writing_trace_events(&mut *writer).map_err(|e| eyre!("{e}"))?;
    writer
        .write_meta_dat("codetracer-move-recorder")
        .map_err(|e| eyre!("{e}"))?;
    writer.close().map_err(|e| eyre!("{e}"))?;
    // After the recording exists: an output folder holds a files/ only
    // beside a recording, so a run cut short is no reason to refuse the
    // next one.
    write_recording_files(out_dir, &texts)?;

    Ok(())
}

/// Convert Move NDJSON trace data into events on the given writer.
///
/// This is the core conversion logic, separated from file I/O so that tests
/// can use a `NonStreamingTraceWriter` for in-memory inspection.
pub fn convert_trace_into_writer(
    trace_data: &[u8],
    source_map: &SourceMapResolver,
    source_path: &Path,
    writer: &mut dyn TraceWriter,
) -> Result<()> {
    convert_trace_into_writer_with_options(
        trace_data,
        source_map,
        source_path,
        writer,
        ConverterOptions::default(),
    )
}

/// Like `convert_trace_into_writer` but accepts a `ConverterOptions`
/// to toggle output enrichments.  See `ConverterOptions` for the
/// available knobs and why they exist.
pub fn convert_trace_into_writer_with_options(
    trace_data: &[u8],
    source_map: &SourceMapResolver,
    source_path: &Path,
    writer: &mut dyn TraceWriter,
    options: ConverterOptions,
) -> Result<()> {
    // Per-package debug info loaded from the Move compiler's
    // `<package_root>/build/<PackageName>/debug_info/<Module>.json`
    // sidecar.  When the source path lives inside a real package
    // (`sui move build`-produced layout), this carries the per-function
    // local / parameter names that we substitute for the synthetic
    // `local_<N>` / `argN` strings.  Synthetic NDJSON fixtures (where
    // no `build/` exists) get an empty store and the converter
    // gracefully falls back to the synthetic names.
    let debug_info = package_debug_info(source_path, &options);
    convert_events(
        trace_data,
        source_map,
        Primary::read(source_path, &options),
        writer,
        options,
        debug_info,
    )
    .map(drop)
}

/// In-memory twin of [`convert_trace_with_debug_info`]: feed `writer`
/// instead of writing a bundle.  Per-PC lines are resolved from
/// `debug_info`.
pub fn convert_trace_into_writer_with_debug_info(
    trace_data: &[u8],
    source_path: &Path,
    debug_info: DebugInfo,
    writer: &mut dyn TraceWriter,
    options: ConverterOptions,
) -> Result<()> {
    convert_events(
        trace_data,
        &SourceMapResolver::empty(),
        Primary::read(source_path, &options),
        writer,
        options.with_debug_info_source_lines(),
        debug_info,
    )
    .map(drop)
}

fn convert_events(
    trace_data: &[u8],
    source_map: &SourceMapResolver,
    primary: Primary,
    writer: &mut dyn TraceWriter,
    options: ConverterOptions,
    debug_info: DebugInfo,
) -> Result<Vec<CarriedText>> {
    // -- 1. Parse NDJSON -------------------------------------------------------
    let text =
        std::str::from_utf8(trace_data).map_err(|e| eyre!("trace data is not valid UTF-8: {e}"))?;

    let mut lines = text.lines();

    // First line: version header
    let version_line = lines.next().ok_or_else(|| eyre!("empty trace data"))?;
    let header: VersionHeader = serde_json::from_str(version_line)
        .map_err(|e| eyre!("failed to parse version header: {e}"))?;
    if header.version != 3 {
        return Err(eyre!(
            "unsupported trace format version: {} (expected 3)",
            header.version
        ));
    }

    // Remaining lines: trace events
    let mut events = Vec::new();
    for (i, line) in lines.enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let event: TraceEvent = serde_json::from_str(line)
            .map_err(|e| eyre!("failed to parse trace event at line {}: {e}", i + 2))?;
        events.push(event);
    }

    let chain = options.chain.unwrap_or_else(|| detect_chain(&events));
    // The role of each top-level frame of an Aptos transaction, by frame id.
    let aptos_phases = match chain {
        MoveChain::Aptos => aptos_transaction_phases(&events),
        MoveChain::Sui => HashMap::new(),
    };

    let Primary {
        path: source_path,
        text: primary_text,
        is_refused,
    } = primary;

    // Instructions with no source position, laid out as listings: a frame
    // without positions steps through the instructions the trace shows.
    let listings = Listings::build(
        &events,
        |module, key, pc| {
            source_map.lookup(module, pc).is_some()
                || (options.resolve_pc_lines_from_debug_info
                    && key
                        .function(&debug_info)
                        .and_then(|fi| fi.pc_to_line(pc))
                        .is_some())
        },
        |key| key.function(&debug_info).is_some(),
    );

    // A source that is not used is not listed: what has no position of its
    // own is on a listing then, if there is one.
    let first_listing = listings.files.first().map(|listing| listing.path.clone());
    let source_path = match &first_listing {
        Some(listing) if is_refused => listing,
        _ => source_path,
    };

    // -- 2. Start the trace ----------------------------------------------------
    //
    // Peek the first OpenFrame/Instruction pair in the event stream to
    // recover the user-facing source position of the first executed
    // bytecode op.  Without this, `TraceWriter::start` pins the entry
    // step at line 1 (the synthetic `module ... {` declaration), which
    // means the entry-step state panel — what the user sees when they
    // first load a trace — is always empty: the very next instruction
    // creates a new step at the real first source line, and every
    // Effect::Write/Read event after it attaches to that new step
    // rather than the synthetic one.  Seeding `start()` with the real
    // first position and then suppressing the duplicate `register_step`
    // for the first matching instruction keeps the entry step aligned
    // with the variables that get written there.  The position is the
    // one that instruction's own step would have: the file its code is
    // in, which need not be the primary `source_path` (a trace recorded
    // for one module's file can enter a function of another), and its
    // debug-info column.
    //
    // The peek is best-effort: if no Instruction has a source mapping
    // (e.g. a hand-rolled fixture with no `build/` debug info and no
    // explicit `SourceMapResolver`) we fall back to line 1 of the
    // primary source verbatim so the legacy single-step behaviour stays
    // intact.  The debug-info half of the lookup is also gated on
    // `options.resolve_pc_lines_from_debug_info` so the
    // snapshot-based unit tests (which use `SourceMapResolver::empty`
    // against fixtures that have a `build/` tree) keep observing
    // the original `line == 1` entry seed.
    let (first_step_path, first_step_line, first_step_column) = first_step(
        &events,
        source_map,
        &debug_info,
        &listings,
        options.resolve_pc_lines_from_debug_info,
        source_path,
    )
    .unwrap_or((source_path, 1, None));

    // Opt the writer into column-aware step encoding *before* the first
    // `start` / `register_step_with_column` call.  Sticky for the
    // lifetime of the trace; gates the writer's `DeltaColumn` (tag
    // 0x07) emission path plus the `meta.dat` bit 4 flag
    // (`FLAG_HAS_COLUMN_AWARE_STEPS`).  Legacy / test-double backends
    // keep the trait default no-op; the canonical Nim writer
    // (production CLI flow) flips the real flag.
    TraceWriter::enable_column_aware_steps(writer);

    // M-capability-flags: the Move trace adapter resolves each
    // bytecode position to a single sub-statement source position
    // via the compiler's `debug_info` code map, so per-column
    // breakpoints AND per-column motions are both meaningful.
    // Advertise both capabilities to the GUI.  See
    // `internal-files.md` §"Column-Aware Capability Flags" in the public
    // codetracer-trace-format-spec repository.
    writer.enable_column_breakpoints_support();
    writer.enable_column_motions_support();

    // Register every source path the trace touches together with its
    // per-line UTF-8 byte-length table (paths.dat Layout A) so the
    // column-aware reader can map the writer-side global byte position
    // back to (line, column) at replay time.  Soft-fails (logged) if
    // the writer rejects the call — the trace remains usable, but
    // columns for that file fall back to `None` on read.
    //
    // Two sources of paths, registered in this order:
    //   1. Per-module debug info: each module's compiler-recorded
    //      `from_file_path` (or its canonical `sources/<Module>.move`
    //      fallback), or a `sui replay` disassembly, with the line-length
    //      table computed at load time.
    //   2. The primary source path passed in (registered even when no
    //      instruction lands on it — keeps metadata coherent), unless its
    //      file is not used.
    let mut registered_paths: HashMap<std::path::PathBuf, ()> = HashMap::new();
    let mut register = |writer: &mut dyn TraceWriter, path: &Path, lengths: &[u32]| {
        if registered_paths.contains_key(path) {
            return;
        }
        if let Err(err) = TraceWriter::register_path_with_line_lengths(writer, path, lengths) {
            eprintln!(
                "[codetracer-move-recorder] register_path_with_line_lengths failed for \
                 {}: {} (column resolution will fall back to None for this file)",
                shown(path),
                err,
            );
        }
        registered_paths.insert(path.to_path_buf(), ());
    };
    // Debug-info paths first: their line tables were computed when the
    // text was loaded, which matters for a path recorded relative to a
    // replay directory — it cannot be re-read from the working directory.
    for (path, lengths) in debug_info.iter_source_line_lengths() {
        register(writer, path, lengths);
    }
    for listing in &listings.files {
        let lengths = crate::move_debug_info::compute_line_lengths(&listing.text);
        register(writer, &listing.path, &lengths);
    }
    let primary_lengths = primary_text
        .as_deref()
        .map(crate::move_debug_info::compute_line_lengths)
        .unwrap_or_default();
    if !is_refused {
        register(writer, source_path, &primary_lengths);
    }

    // The texts the recording names, to be carried in its `files/` folder.
    let mut carried: Vec<CarriedText> = debug_info
        .iter_source_texts()
        .map(|(path, text)| CarriedText {
            path: path.to_path_buf(),
            text: text.to_string(),
        })
        .collect();
    if let Some(text) = primary_text
        && !carried.iter().any(|c| c.path == source_path)
    {
        carried.push(CarriedText {
            path: source_path.to_path_buf(),
            text,
        });
    }

    TraceWriter::start(writer, first_step_path, Line(first_step_line as i64));
    // The files a step stands on: only their texts travel with the
    // recording.
    let mut stepped_paths: std::collections::HashSet<std::path::PathBuf> =
        std::collections::HashSet::from([first_step_path.to_path_buf()]);
    // `start` takes no column.  It leaves the entry step pending, and a
    // column delta written now lands on that pending step — the way
    // `register_step_with_column` places every later step's column.
    if let Some(column) = first_step_column
        && column > 1
    {
        TraceWriter::write_delta_column(writer, i64::from(column) - 1);
    }

    // Register common Move types.
    let mut type_ids = TypeIds::register(writer);

    // -- 3. Walk trace events --------------------------------------------------
    // Per-source-line stepping requires us to track:
    //   * `prev_line`: the source line of the last emitted step, so a run of
    //     same-line bytecode instructions collapses to a single step (basic
    //     dedup invariant — see
    //     `tests/test_comprehensive.rs::test_source_map_dedup_same_line_no_duplicate_steps`).
    //   * `prev_pc`:   the bytecode `pc` of the previously processed
    //     `Instruction` event.  When the next `pc` is *less than* `prev_pc`
    //     (a backward branch in the bytecode stream) we are re-entering the
    //     loop body for another iteration; force-emit a step at that point
    //     even when the resolved source line is unchanged so a `for i in
    //     0..N { body }` loop produces N step events at the body line, not
    //     just one — see
    //     `tests/test_full_coverage.rs::test_loops_one_step_per_source_line`
    //     and the CodeTracer recorder test requirements, which state that
    //     "a `for i in 0..10` loop must produce exactly 10 step events at
    //     the loop body".
    //
    // Both pieces of state belong to the *current execution context*; they
    // are reset to `None` whenever a frame is opened or closed so that
    // crossing a call boundary does not spuriously fire (or suppress) a
    // backward-jump step in the caller.
    //
    // `prev_line` is *seeded* to the line we just gave `TraceWriter::start`,
    // for an instruction that comes before any frame opens.  The first
    // `OpenFrame` resets it like every other: the start step is
    // `<toplevel>`'s, and the entry function needs a step of its own for
    // its arguments, even on the same line.
    let mut prev_line: Option<u32> = Some(first_step_line);
    let mut prev_pc: Option<u64> = None;
    // The FILE of the last emitted step, where a step's file can differ
    // from its frame's: an Aptos module positioned on its published source
    // carries code the compiler inlined from other modules, positioned in
    // their files ([`FunctionDebugInfo::pc_path`]).  Moving to another file
    // at the same line number is a new position.  `None` — as seeded, and
    // after every reset beside `prev_line` — compares equal to anything, so
    // a recording with no such pcs steps exactly as it did without this.
    let mut prev_step_file: Option<std::path::PathBuf> = None;

    // Stack of currently open frames so that `Effect::Write` /
    // `Effect::Read` events can name locals, and `Instruction` events can
    // resolve lines, using the debug info of the *enclosing* frame.  Push
    // on `OpenFrame`, pop on `CloseFrame`.
    let mut frame_stack: Vec<FrameKey> = Vec::new();
    // Per open frame: whether it has a step of its own yet, and where that
    // step stands when the frame calls before its first instruction (its
    // function's header).
    let mut frame_steps: Vec<(bool, Option<(std::path::PathBuf, u32)>)> = Vec::new();
    // The module of the outer (toplevel) frame.  When a callee runs in
    // a *different* user-code module (`address == 0x0`) than this
    // outer module, the recorder qualifies the function-table entry
    // as `module::name` so cross-module calls across a `friend`
    // boundary surface with their owning module preserved.  Stdlib
    // calls (`0x1::*`, `0x2::*`, ...) keep their bare name to stay
    // compatible with the pre-existing function-table conventions
    // exercised by the M5–M8 fixtures.  See
    // `tests/test_full_coverage.rs::test_friend_visibility_test_via_ct_print_full`.
    let mut outer_module: Option<String> = None;
    // Track the most recently observed Move VM `Instruction` mnemonic and the
    // value of the most recent `Effect::Pop`.  These two pieces of state are
    // needed solely to recover the abort code on `Effect::ExecutionError`:
    // the Move v3 trace format models an `abort` as the sequence
    //   Instruction{ABORT}  ->  Effect::Pop(<code>)  ->  Effect::ExecutionError("ABORTED")
    // i.e. the abort code arrives one event *before* the error marker, then
    // the marker itself carries no code.  Without stitching the two together
    // here, the io_event we emit for the abort would discard the code and
    // every abort site would surface as the indistinguishable string
    // "ABORTED" — see `tests/test_full_coverage.rs::test_abort_io_event_carries_abort_code`.
    let mut prev_instruction: Option<String> = None;
    let mut last_popped_value: Option<SerializableMoveValue> = None;

    // Index of the programmable-transaction-block command now running;
    // advanced as each command's `External` end marker is seen.
    let mut ptb_command: usize = 0;

    for event in &events {
        match event {
            TraceEvent::OpenFrame { frame, .. } => {
                // A frame that calls before its first instruction gets its
                // step first, on its function's header: a call without a
                // step of its own is placed at the last step, which must
                // be its caller's, never one of a frame further out.
                step_on_header(writer, &mut frame_steps, &mut stepped_paths);
                let key = FrameKey::of(frame);
                // A native runs no instruction and has no step, whatever
                // the debug info says of its declaration.
                let header = if frame.is_native {
                    None
                } else {
                    listings
                        .header(&key)
                        .map(|(p, l)| (p.to_path_buf(), l))
                        .or_else(|| {
                            let function = key.function(&debug_info)?;
                            let path = key.source_path(&debug_info)?;
                            Some((path.to_path_buf(), function.definition_line))
                        })
                };
                frame_steps.push((false, header));
                frame_stack.push(key);
                // Reset per-frame step bookkeeping: a backward-pc
                // relative to the caller's last instruction is
                // meaningless for the callee, and the callee's first
                // instruction must always get a step.  The first frame
                // too: the entry step `TraceWriter::start` registered
                // belongs to `<toplevel>`, so without a step of its own
                // the entry function's arguments, staged for its first
                // step, would land on the first step of the function it
                // calls.
                prev_line = None;
                prev_pc = None;
                prev_step_file = None;

                // Detect `sui::event::emit<T>(payload)` — the canonical
                // Sui native used to publish a typed event from a Move
                // module.  When the OpenFrame names the `event::emit`
                // native at address `0x2`, surface a structured
                // `EventLogKind::TraceLogEvent` ahead of the call_entry
                // so downstream consumers can recover the typed payload
                // (struct name, field map) without re-parsing the
                // printed form.  See
                // `tests/test_full_coverage.rs::test_event_emit_test_via_ct_print_full`
                // for the strict shape pin.
                if let Some(param) = event_emit_payload(chain, frame) {
                    let payload_text = render_move_event_payload(param.inner_value());
                    TraceWriter::register_special_event(
                        writer,
                        EventLogKind::TraceLogEvent,
                        "MoveEvent",
                        &payload_text,
                    );
                }

                // Surface a per-frame visibility tag (Move 2024
                // `public(package)`, the legacy `public(friend)`, the
                // Sui one-time `init` entry, etc.) as a structured
                // `MoveCallVisibility` `TraceLogEvent` immediately
                // preceding the `call_entry`.  Sui's real v3 trace
                // format does not emit visibility today, so this fires
                // only for synthetic NDJSON that carries a non-empty
                // `frame.visibility`.  Pinned by:
                //   * `tests/test_full_coverage.rs::test_public_package_test_via_ct_print_full`
                //   * `tests/test_full_coverage.rs::test_module_init_test_via_ct_print_full`
                if let Some(visibility) = frame.visibility.as_deref()
                    && !visibility.is_empty()
                {
                    TraceWriter::register_special_event(
                        writer,
                        EventLogKind::TraceLogEvent,
                        "MoveCallVisibility",
                        visibility,
                    );
                }

                let is_toplevel = outer_module.is_none();
                if is_toplevel {
                    outer_module = Some(frame.module.name.clone());

                    // Surface the toplevel test/entry-function invocation
                    // as a `MoveTestEntry` `TraceLogEvent` so the
                    // event-log pane has at least one row even when the
                    // traced function performs no `sui::event::emit` /
                    // abort / visibility-tagged calls.  Without this
                    // hint, simple unit-test traces (the only kind the
                    // GUI tests record on machines without on-chain
                    // fixtures) surface an empty event log, which is
                    // indistinguishable from a broken event-log pipeline
                    // and silently fails the `loadedEventLog` /
                    // `event log has at least one event` contract from
                    // `move_example.spec.ts`.
                    //
                    // Opt-in via `ConverterOptions::emit_test_entry_event`
                    // so the snapshot-based unit tests in
                    // `tests/test_full_coverage.rs` that pin
                    // `io_events == 0` for non-event-emitting fixtures
                    // continue to pass — the CLI's `record` subcommand
                    // enables this flag when driving the full
                    // `move test --trace` pipeline.
                    //
                    // We emit one event per *toplevel* OpenFrame so
                    // multi-frame fixtures (the on-chain `sui replay`
                    // path that opens several test frames in sequence)
                    // surface one row per frame.  Inner / nested
                    // OpenFrames remain unannotated: their existence
                    // is already captured by the `call_entry` records
                    // that drive the call-trace pane.
                    if options.emit_test_entry_event {
                        let qualified = format!("{}::{}", frame.module.name, frame.function_name);
                        TraceWriter::register_special_event(
                            writer,
                            EventLogKind::TraceLogEvent,
                            "MoveTestEntry",
                            &qualified,
                        );
                    }
                }
                // An Aptos transaction runs its prologue, any argument
                // constructors, its payload and its epilogue as separate
                // top-level frames.  Each is announced with its role, so
                // the payload is found without knowing the framework's
                // function names.
                if let Some(phase) = aptos_phases.get(&frame.frame_id) {
                    TraceWriter::register_special_event(
                        writer,
                        EventLogKind::TraceLogEvent,
                        "MoveTransactionPhase",
                        &format!(
                            "{}: {}",
                            phase.label(),
                            aptos_function_id(&frame.module, &frame.function_name)
                        ),
                    );
                }
                // Aptos frames are named by their full function id
                // (`0x1::coin::transfer`): framework modules share short
                // function names (`transfer` exists in `coin`,
                // `fungible_asset`, `aptos_account`, ...), and the first
                // top-level frame is the prologue, so the outer-module
                // rule below would name every frame by its bare name.
                let display_name = match chain {
                    MoveChain::Aptos => aptos_function_id(&frame.module, &frame.function_name),
                    MoveChain::Sui => qualified_function_name(
                        outer_module.as_deref(),
                        &frame.module,
                        &frame.function_name,
                    ),
                };
                // A function is located in the file of the module that
                // defines it, at its definition line, when debug info
                // knows both; otherwise at the primary source, line 1.
                let frame_key = FrameKey::of(frame);
                let fn_path = frame_key.source_path(&debug_info).unwrap_or(source_path);
                let fn_line = frame_key
                    .function(&debug_info)
                    .map_or(1, |d| d.definition_line);
                let fn_id = TraceWriter::ensure_function_id(
                    writer,
                    &display_name,
                    fn_path,
                    Line(fn_line as i64),
                );

                // Stage each formal parameter as a call arg via the
                // canonical TraceWriter::arg(name, value) entry point so
                // the call record carries them.  Move's v3 trace format
                // delivers parameters per `OpenFrame` in `frame.parameters`
                // — mirrors the Ruby (1.22) / JS (1.38) call-arg staging
                // pattern used by other recorder audits.
                //
                // When the package's `build/<pkg>/debug_info/<module>.json`
                // sidecar is available we look up the source-level
                // parameter names (`a`, `b`, `factor`, ...) from the
                // Move compiler's debug info; otherwise we fall back to
                // synthetic positional names (`arg0`, `arg1`, ...) so
                // hand-rolled NDJSON fixtures without a `build/` dir
                // continue to work.
                let frame_dbg = frame_key.function(&debug_info);
                for (idx, param) in frame.parameters.iter().enumerate() {
                    let value = convert_trace_value(param, &mut type_ids, writer);
                    let arg_name = frame_dbg
                        .and_then(|d| d.parameters.get(idx))
                        .cloned()
                        .unwrap_or_else(|| format!("arg{idx}"));
                    let _ = TraceWriter::arg(writer, &arg_name, value);
                }

                TraceWriter::register_call(writer, fn_id, vec![]);
            }

            TraceEvent::CloseFrame { return_values, .. } => {
                // Move functions can return zero, one, or multiple values
                // (tuple returns, e.g. `fun compute_triple(...): (u64, u64, u64)`).
                // The Move VM v3 trace format encodes the *full* tuple as
                // distinct elements in the `return_` array.  Prior behaviour
                // surfaced only `return_[0]`, silently truncating the tuple
                // and leaving consumers no way to recover the trailing
                // elements (see
                // `tests/test_full_coverage.rs::test_nested_calls_tuple_return_decodes_full_tuple`).
                // We now wrap >=2 return values in a typed
                // `ValueRecord::Tuple`; single-value and void returns are
                // unchanged so the existing scalar-return tests stay intact.
                let ret_val = match return_values.len() {
                    0 => NONE_VALUE,
                    1 => convert_trace_value(&return_values[0], &mut type_ids, writer),
                    _ => {
                        let elements: Vec<ValueRecord> = return_values
                            .iter()
                            .map(|v| convert_trace_value(v, &mut type_ids, writer))
                            .collect();
                        ValueRecord::Tuple {
                            elements,
                            type_id: type_ids.tuple_id,
                        }
                    }
                };

                TraceWriter::register_return(writer, ret_val);
                frame_stack.pop();
                frame_steps.pop();
                // Reset per-frame step bookkeeping on close as well so the
                // caller's next instruction (which resumes after the call)
                // is judged against the caller's own prior pc/line, not a
                // stale value carried over from the callee.
                prev_line = None;
                prev_pc = None;
                prev_step_file = None;
            }

            TraceEvent::Instruction {
                pc, instruction, ..
            } => {
                // Emit a CodeTracer `step` event when the source map
                // resolves the current `(module, pc)` AND EITHER:
                //   (a) the resolved source line differs from `prev_line`
                //       (we crossed a source-line boundary), OR
                //   (b) `prev_pc` is set and `*pc < prev_pc` (the Move VM
                //       took a backward branch — i.e. another iteration of
                //       a loop body re-entered the same source line).
                //
                // The (b) clause is what makes a `for i in 0..N { body }`
                // loop surface N step events at the body line rather than
                // just one — without it the dedup in (a) would collapse
                // every iteration into a single step and the recorder would
                // not satisfy the CodeTracer recorder test requirements,
                // which say that "a `for i in 0..10` loop must produce
                // exactly 10 step events at the loop body".
                //
                // The explicit `SourceMapResolver` (legacy, hand-built)
                // takes precedence so synthetic NDJSON tests pinned to
                // bespoke pc→line tables stay green.  When that returns
                // nothing we fall back to the per-package debug-info
                // sidecar loaded from `build/<pkg>/debug_info/<module>.json`
                // — this is the canonical path for traces generated by
                // `sui move test --trace` / `aptos move trace` and is
                // what the `ct record path/to/foo.move` flow relies on
                // for real per-source-line stepping.  Without it, every
                // bytecode instruction would resolve to line 1 (the
                // synthetic `TraceWriter::start` line) and the GUI
                // call-trace / step-navigation panes would collapse the
                // entire run to a single step (see
                // GUI-Test-Stabilization-2026-05.status.org M5).
                // The module of the frame that runs: after a call
                // returns, the caller's again.
                let module_name = frame_stack.last().map_or("", |k| k.module.as_str());
                let line = source_map
                    .lookup(module_name, *pc)
                    .map(|(_, line)| line)
                    .or_else(|| {
                        if !options.resolve_pc_lines_from_debug_info {
                            return None;
                        }
                        // The PC space is per-function in the Move VM,
                        // so we resolve against the *currently active*
                        // frame's binary_member_index (top of
                        // `frame_stack`).  Falling back to "any function
                        // in the module" would mis-attribute PCs that
                        // happen to collide across functions.
                        frame_stack
                            .last()?
                            .function(&debug_info)
                            .and_then(|fi| fi.pc_to_line(*pc))
                    });
                // Look up the column for this PC via the debug-info
                // `code_map` entry (1-based byte column on the resolved
                // line).  Gated on `resolve_pc_lines_from_debug_info`
                // for the same reason as the line fallback — the
                // legacy `SourceMapResolver` carries only lines, so
                // when it answers we forward `column=None` (line-only
                // step).  Synthesised entry/exit ops without a
                // `code_map` entry also resolve to `None`, which the
                // column-aware reader treats as "no column override".
                let column = if options.resolve_pc_lines_from_debug_info {
                    frame_stack
                        .last()
                        .and_then(|k| k.function(&debug_info))
                        .and_then(|fi| fi.pc_to_column(*pc))
                } else {
                    None
                };
                // The step belongs to the file of the module whose code is
                // running, which in a multi-package transaction is rarely
                // the primary source — or, for an instruction the compiler
                // inlined from another module, to that module's file.  An
                // instruction with no source position stands on its line
                // of the module's listing.
                let position = match line {
                    Some(line) => Some((
                        frame_stack
                            .last()
                            .and_then(|k| {
                                k.function(&debug_info)
                                    .and_then(|fi| fi.pc_path(*pc))
                                    .or_else(|| k.source_path(&debug_info))
                            })
                            .unwrap_or(source_path),
                        line,
                        column,
                    )),
                    None => frame_stack
                        .last()
                        .and_then(|k| listings.position(k, *pc))
                        .map(|(path, line)| (path, line, None)),
                };
                if let Some((step_path, line, column)) = position {
                    let line_changed = prev_line != Some(line)
                        || prev_step_file.as_deref().is_some_and(|f| f != step_path);
                    let backward_jump = prev_pc.is_some_and(|p| *pc < p);
                    if line_changed || backward_jump {
                        // M-move: column-aware step emission.  Forward
                        // `Some(column)` when the compiler debug info
                        // recorded one (1-based byte column on `line`);
                        // forward `None` otherwise so the reader records
                        // a line-only step (DeltaLine, no DeltaColumn
                        // override).  Mirrors the EVM recorder's M14
                        // pattern.
                        TraceWriter::register_step_with_column(
                            writer,
                            step_path,
                            Line(line as i64),
                            column.map(|c| Line(c as i64)),
                        );
                        if !stepped_paths.contains(step_path) {
                            stepped_paths.insert(step_path.to_path_buf());
                        }
                        prev_line = Some(line);
                        prev_step_file = Some(step_path.to_path_buf());
                        if let Some((stepped, _)) = frame_steps.last_mut() {
                            *stepped = true;
                        }
                    }
                }
                prev_pc = Some(*pc);
                // Remember the instruction so the upcoming `Effect::Pop` /
                // `Effect::ExecutionError` pair can recognise an abort and
                // recover the code (see `last_popped_value` below).
                prev_instruction = Some(instruction.clone());
            }

            TraceEvent::Effect(effect) => {
                // A value recorded before the frame's first instruction
                // belongs to a step of that frame: its header.
                step_on_header(writer, &mut frame_steps, &mut stepped_paths);
                // Filter VM stack temporaries (`stack_top`, `popped`, `%`-prefixed
                // compiler temps) and redundant `Effect::Read` duplicates when
                // stepping Move source lines via debug info, while preserving full
                // stack/read visibility for bytecode disassembly (`.masm`) and
                // non-debug-info traces.
                let filter_vm_temps = options.resolve_pc_lines_from_debug_info
                    && prev_step_file
                        .as_deref()
                        .unwrap_or(source_path)
                        .extension()
                        .is_some_and(|e| e.eq_ignore_ascii_case("move"));
                match effect {
                    Effect::Write {
                        location,
                        root_value_after_write,
                    } => {
                        let name = location_name(&frame_stack, &debug_info, location);
                        if !(filter_vm_temps && name.starts_with('%')) {
                            let val = convert_move_value(
                                root_value_after_write.inner_value(),
                                &mut type_ids,
                                writer,
                            );
                            TraceWriter::register_variable_with_full_value(writer, &name, val);
                        }
                    }
                    Effect::Read {
                        location,
                        root_value_read,
                        ..
                    } => {
                        if !filter_vm_temps {
                            let name = location_name(&frame_stack, &debug_info, location);
                            let val = convert_move_value(
                                root_value_read.inner_value(),
                                &mut type_ids,
                                writer,
                            );
                            TraceWriter::register_variable_with_full_value(writer, &name, val);
                        }
                    }
                    Effect::Push(value) => {
                        if !filter_vm_temps {
                            let val =
                                convert_move_value(value.inner_value(), &mut type_ids, writer);
                            TraceWriter::register_variable_with_full_value(
                                writer,
                                "stack_top",
                                val,
                            );
                        }
                    }
                    Effect::Pop(value) => {
                        let inner = value.inner_value();
                        if !filter_vm_temps {
                            let val = convert_move_value(inner, &mut type_ids, writer);
                            TraceWriter::register_variable_with_full_value(writer, "popped", val);
                        }
                        // Cache the popped value verbatim so an immediately-
                        // following `Effect::ExecutionError("ABORTED")` can
                        // stitch the abort code into the io_event payload.
                        last_popped_value = Some(inner.clone());
                    }
                    Effect::ExecutionError(error) => {
                        // Surface execution errors as an Error special event so
                        // they appear in the CodeTracer event-log pane.  Prior
                        // behaviour silently dropped the message via eprintln!.
                        // `metadata` carries a stable tag the frontend can key
                        // off; `content` is the human-readable message.
                        //
                        // The Move VM v3 trace format encodes a Move `abort` as
                        //   Instruction{ABORT} -> Effect::Pop(<code>) -> Effect::ExecutionError("ABORTED")
                        // and the `ExecutionError` payload itself carries the
                        // bare marker `"ABORTED"` with no code.  Recover the
                        // code from the immediately preceding `Pop` so that
                        // distinct abort sites surface distinct io_event
                        // payloads (e.g. `"ABORTED: code 42"` rather than the
                        // ambiguous `"ABORTED"` shared by every abort).
                        let content = if error == "ABORTED"
                            && prev_instruction.as_deref() == Some("ABORT")
                            && let Some(code) =
                                last_popped_value.as_ref().and_then(abort_code_from_value)
                        {
                            format!("ABORTED: code {code}")
                        } else {
                            error.clone()
                        };
                        TraceWriter::register_special_event(
                            writer,
                            EventLogKind::Error,
                            "MoveExecutionError",
                            &content,
                        );
                    }
                    Effect::DataLoad { .. } => {
                        // Data load effects are informational; nothing to emit.
                    }
                }
            }

            TraceEvent::External(ext) => {
                // External effects are recorded outside the Move VM's
                // stack/local state.  On-chain they carry the PTB's
                // command structure; route every kind through the
                // canonical `register_special_event` entry point so the
                // trace keeps a structured record rather than dropping
                // it.  `TraceLogEvent` (the "structured trace event"
                // bucket shared with Solana's non-stdout syscalls — see
                // Solana audit 1.44) keeps them out of the program-log
                // pane.  Commands are numbered in execution order, which
                // is the order of the PTB summary.
                let (tag, content) = match ExternalEffect::classify(ext) {
                    ExternalEffect::PtbSummary(commands) => (
                        "MovePtbSummary",
                        commands
                            .iter()
                            .enumerate()
                            .map(|(i, c)| format!("{i}: {c}"))
                            .collect::<Vec<_>>()
                            .join("\n"),
                    ),
                    ExternalEffect::MoveCallStart => {
                        let content = format!("start {ptb_command}: MoveCall");
                        ("MovePtbCommand", content)
                    }
                    ExternalEffect::MoveCallEnd => {
                        let content = format!("end {ptb_command}: MoveCall");
                        ptb_command += 1;
                        ("MovePtbCommand", content)
                    }
                    ExternalEffect::PtbCommand { name, description } => {
                        let content = format!("{ptb_command}: {name} ({description})");
                        ptb_command += 1;
                        ("MovePtbCommand", content)
                    }
                    ExternalEffect::Kind(kind) => ("MoveExternalEffect", kind),
                    ExternalEffect::Other(json) => ("MoveExternalEffect", json),
                };
                TraceWriter::register_special_event(
                    writer,
                    EventLogKind::TraceLogEvent,
                    tag,
                    &content,
                );
            }
        }
    }

    // Close the implicit toplevel frame opened by `TraceWriter::start`.
    TraceWriter::register_return(writer, NONE_VALUE);

    if !listings.files.is_empty() {
        let n = listings.files.len();
        eprintln!(
            "[codetracer-move-recorder] No source positions for {n} module{}: their steps show \
             the instructions the trace names (files/listings/ in the recording).",
            if n == 1 { "" } else { "s" }
        );
    }
    // A recording is passed on: it carries the files its steps stand on,
    // not every module the run loaded.
    carried.retain(|c| stepped_paths.contains(&c.path));
    // The listings travel in files/ with them, all of them: only the
    // recording has their texts.
    carried.extend(listings.files.into_iter().map(|listing| CarriedText {
        path: listing.path,
        text: listing.text,
    }));
    Ok(carried)
}

/// The debug info of the package `source_path` is in.
fn package_debug_info(source_path: &Path, options: &ConverterOptions) -> DebugInfo {
    if options.primary_is_derived {
        DebugInfo::discover(source_path)
    } else {
        DebugInfo::discover_for_named(source_path)
    }
}

/// The recording's primary source. Read once: the same text gives the line
/// table and the copy the recording carries.
struct Primary<'a> {
    path: &'a Path,
    text: Option<String>,
    /// The file is there and is not used: `path` is not its path.
    is_refused: bool,
}

impl<'a> Primary<'a> {
    fn read(path: &'a Path, options: &ConverterOptions) -> Self {
        if options.primary_names_no_file {
            return Self {
                path,
                text: None,
                is_refused: false,
            };
        }
        let text = if options.primary_is_derived {
            Project::of_package(path.parent().unwrap_or(path))
                .map_err(|e| NotTaken::Missing(e.to_string()))
                .and_then(|project| match project.read(path) {
                    Err(NotTaken::Refused(reason)) if !project.has_folder() => Err(
                        NotTaken::Refused(format!("{reason}; name it with --source")),
                    ),
                    other => other,
                })
        } else {
            project_files::read_named(path)
        };
        if let Err(NotTaken::Refused(reason)) = &text {
            project_files::warn(path, reason);
            // Nor does the recording list it.
            return Self {
                path: Path::new(NO_SOURCE),
                text: None,
                is_refused: true,
            };
        }
        Self {
            path,
            text: text.ok(),
            is_refused: false,
        }
    }

    /// The path that names the recording. Of a file that is not used it is
    /// the name as it was given, and not where a link leads.
    fn program(&self, given: &'a Path) -> &'a Path {
        if !self.is_refused {
            given
        } else {
            given.file_stem().map_or(given, Path::new)
        }
    }
}

/// A text the recording names in its path list, with the bytes its lines
/// were computed from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CarriedText {
    /// The path as the recording names it: absolute for an author's file,
    /// relative to the replay folder for a disassembly.
    pub path: std::path::PathBuf,
    pub text: String,
}

/// The name below `files/` a recorded path stands for, by CodeTracer's rule
/// (`src/common/recording_names.nim`, `recordingName`, with absolute paths
/// as names and `..` parts resolved as text): `\\` and `/` both separate
/// parts on every OS; an absolute path stands for itself with its root
/// dropped (`/a/b` is `a/b`, `C:\\a\\b` is `a/b`, `\\\\host\\share\\a` is
/// `host/share/a`); `.` and empty parts are dropped; a `..` part takes away
/// the part before it.  `None` for an empty path, one with a NUL, one whose
/// `..` has no part before it, one with a `:` past its drive, and one that
/// names nothing.
pub fn recording_file_name(path: &Path) -> Option<std::path::PathBuf> {
    let raw = path.to_str()?;
    if raw.is_empty() || raw.contains('\0') {
        return None;
    }
    let mut text = raw.replace('\\', "/");
    let bytes = text.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        text = text[2..].to_string();
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in text.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            // A drive anywhere but at the start (CodeTracer refuses a
            // first part that is one), or an alternate data stream: on
            // Windows such a part would leave files/.
            part if part.contains(':') => return None,
            part => parts.push(part),
        }
    }
    (!parts.is_empty()).then(|| parts.iter().collect())
}

/// Write each text into `<out_dir>/files/<name>`.  Nothing is written
/// outside `files/`: a name with a `..` part is refused, no link on the
/// way is followed (an existing link is refused), and every file is
/// created new.  A refused text is named on stderr and left out.
fn write_recording_files(out_dir: &Path, texts: &[CarriedText]) -> Result<()> {
    let root = out_dir.join("files");
    // A run replaces what an earlier run into the same folder carried: no
    // old text may stand in for this recording's.  A link there is removed,
    // never followed.
    remove_recording_files(&root)?;
    if texts.is_empty() {
        return Ok(());
    }
    // One text per name: two different texts for one name are refused, so
    // that no step reads the other one.
    let mut by_name: HashMap<std::path::PathBuf, &CarriedText> = HashMap::new();
    let mut refused: Vec<std::path::PathBuf> = Vec::new();
    for carried in texts {
        let Some(name) = recording_file_name(&carried.path) else {
            continue;
        };
        match by_name.get(&name) {
            Some(other) if other.text != carried.text => refused.push(name),
            Some(_) => {}
            None => {
                by_name.insert(name, carried);
            }
        }
    }
    for name in &refused {
        by_name.remove(name);
        eprintln!(
            "[codetracer-move-recorder] warning: {} stands for two different texts; neither is \
             carried in the recording",
            shown(name)
        );
    }
    for carried in texts {
        if recording_file_name(&carried.path).is_none() {
            eprintln!(
                "[codetracer-move-recorder] warning: {} is not carried in the recording: its \
                 name leaves the recording's files/ folder",
                shown(&carried.path)
            );
        }
    }
    let mut names: Vec<_> = by_name.into_iter().collect();
    names.sort_by(|a, b| a.0.cmp(&b.0));
    for (_, carried) in names {
        if let Err(reason) = write_below(&root, carried) {
            eprintln!(
                "[codetracer-move-recorder] warning: {} is not carried in the recording: {reason}",
                shown(&carried.path)
            );
        }
    }
    Ok(())
}

/// Refuse an output folder whose `files/` was not left by a recording: one
/// is replaced only when a `.ct` lies beside it.
pub fn check_recording_files_replaceable(out_dir: &Path) -> Result<()> {
    if std::fs::symlink_metadata(out_dir.join("files")).is_err() {
        return Ok(());
    }
    let holds_a_recording = std::fs::read_dir(out_dir)
        .map_err(|e| eyre!("cannot read {}: {e}", out_dir.display()))?
        .filter_map(|entry| entry.ok())
        .any(|entry| entry.path().extension().is_some_and(|e| e == "ct"));
    if holds_a_recording {
        Ok(())
    } else {
        Err(eyre!(
            "{} holds a files/ folder and no recording: a recording's files/ would replace it; \
             choose another output folder",
            out_dir.display()
        ))
    }
}

/// Remove `<out>/files` left by an earlier run: a link is removed as a link.
pub fn remove_recording_files(root: &Path) -> Result<()> {
    match std::fs::symlink_metadata(root) {
        Err(_) => Ok(()),
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(root)
            .map_err(|e| eyre!("cannot replace {}: {e}", root.display())),
        Ok(_) => {
            std::fs::remove_file(root).map_err(|e| eyre!("cannot replace {}: {e}", root.display()))
        }
    }
}

fn write_below(root: &Path, carried: &CarriedText) -> std::result::Result<(), String> {
    use std::io::Write;
    let name = recording_file_name(&carried.path)
        .ok_or_else(|| "its name leaves the recording's files/ folder".to_string())?;
    // Every folder from `files/` down is a real folder: created here, or
    // already one, never a link.
    let mut dir = root.to_path_buf();
    let parents: Vec<_> = name
        .parent()
        .map(|p| p.components().collect())
        .unwrap_or_default();
    for part in std::iter::once(None).chain(parents.into_iter().map(Some)) {
        if let Some(part) = part {
            dir.push(part);
        }
        match std::fs::symlink_metadata(&dir) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(format!("{} is a link", dir.display()));
            }
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(format!("{} is not a folder", dir.display())),
            Err(_) => std::fs::create_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?,
        }
    }
    let file = root.join(&name);
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&file)
        .map_err(|e| format!("{}: {e}", file.display()))?;
    out.write_all(carried.text.as_bytes())
        .map_err(|e| format!("{}: {e}", file.display()))
}

/// Holds pre-registered CodeTracer type IDs for Move types.
///
/// Per-struct `TypeId`s for named Move structs are populated lazily via
/// [`TypeIds::ensure_struct`] as the converter encounters them — the
/// generic `struct_id` (registered with the bare `"struct"` lang-name)
/// remains as the fallback for anonymous / un-named struct payloads.
pub struct TypeIds {
    pub u8_id: TypeId,
    pub u16_id: TypeId,
    pub u32_id: TypeId,
    pub u64_id: TypeId,
    pub u128_id: TypeId,
    pub u256_id: TypeId,
    pub i8_id: TypeId,
    pub i16_id: TypeId,
    pub i32_id: TypeId,
    pub i64_id: TypeId,
    pub i128_id: TypeId,
    pub i256_id: TypeId,
    pub bool_id: TypeId,
    pub address_id: TypeId,
    pub struct_id: TypeId,
    pub vector_id: TypeId,
    pub tuple_id: TypeId,
    pub string_id: TypeId,
    /// Type id used for `&T` immutable references — registered with
    /// `TypeKind::Ref` so downstream consumers can distinguish a
    /// borrowed reference from an owned printed-form payload.  Move
    /// has no per-pointee reference type registry today, so all
    /// `&T` / `&mut T` parameters share this generic id (the
    /// pointee carries its own typed `TypeId` on the `dereferenced`
    /// child).
    pub ref_id: TypeId,
    /// Type id used for `&mut T` mutable references — registered as
    /// `TypeKind::Ref` with the lang-name `"&mut"` so the Reference
    /// payload's mutability is reflected in the registered type as
    /// well as the `mutable` flag on the value record.
    pub mut_ref_id: TypeId,
    /// Lazily registered per-struct-name `TypeKind::Struct` ids so that
    /// `ValueRecord::Struct { type_id, .. }` carries a stable, named
    /// type for downstream consumers (ct-print, frontend) instead of
    /// the generic `struct_id` fallback.
    structs: HashMap<String, TypeId>,
}

impl TypeIds {
    fn register(writer: &mut dyn TraceWriter) -> Self {
        Self {
            u8_id: TraceWriter::ensure_type_id(writer, TypeKind::Int, "u8"),
            u16_id: TraceWriter::ensure_type_id(writer, TypeKind::Int, "u16"),
            u32_id: TraceWriter::ensure_type_id(writer, TypeKind::Int, "u32"),
            u64_id: TraceWriter::ensure_type_id(writer, TypeKind::Int, "u64"),
            u128_id: TraceWriter::ensure_type_id(writer, TypeKind::Int, "u128"),
            u256_id: TraceWriter::ensure_type_id(writer, TypeKind::Int, "u256"),
            bool_id: TraceWriter::ensure_type_id(writer, TypeKind::Bool, "bool"),
            address_id: TraceWriter::ensure_type_id(writer, TypeKind::String, "address"),
            struct_id: TraceWriter::ensure_type_id(writer, TypeKind::Struct, "struct"),
            vector_id: TraceWriter::ensure_type_id(writer, TypeKind::Seq, "vector"),
            tuple_id: TraceWriter::ensure_type_id(writer, TypeKind::Tuple, "tuple"),
            string_id: TraceWriter::ensure_type_id(writer, TypeKind::String, "string"),
            ref_id: TraceWriter::ensure_type_id(writer, TypeKind::Ref, "&"),
            mut_ref_id: TraceWriter::ensure_type_id(writer, TypeKind::Ref, "&mut"),
            // Registered after every pre-existing type, so the ids that
            // traces without signed integers record are unchanged.
            i8_id: TraceWriter::ensure_type_id(writer, TypeKind::Int, "i8"),
            i16_id: TraceWriter::ensure_type_id(writer, TypeKind::Int, "i16"),
            i32_id: TraceWriter::ensure_type_id(writer, TypeKind::Int, "i32"),
            i64_id: TraceWriter::ensure_type_id(writer, TypeKind::Int, "i64"),
            i128_id: TraceWriter::ensure_type_id(writer, TypeKind::Int, "i128"),
            i256_id: TraceWriter::ensure_type_id(writer, TypeKind::Int, "i256"),
            structs: HashMap::new(),
        }
    }

    /// Resolve (and lazily register) a `TypeKind::Struct` `TypeId` keyed
    /// by `(name, type_args)`.  Phantom-type instantiations of the same
    /// underlying struct (e.g. `TypedCoin<USD>` vs `TypedCoin<EUR>`) share
    /// runtime layout but must surface as distinct `TypeId`s so downstream
    /// consumers can tell them apart in the type table.  When `type_args`
    /// is empty we register the struct under its bare `name` (preserving
    /// pre-2026-05 behaviour); when present, we register under the
    /// canonical `name<arg0,arg1,...>` form using each arg's `name`
    /// extracted from the trace JSON (e.g. `TypedCoin<USD>`).  See
    /// `tests/test_full_coverage.rs::test_phantom_types_test_via_ct_print_full`.
    fn ensure_parameterised_struct(
        &mut self,
        writer: &mut dyn TraceWriter,
        name: &str,
        type_args: &[serde_json::Value],
    ) -> TypeId {
        if name.is_empty() && type_args.is_empty() {
            return self.struct_id;
        }
        let key = parameterised_struct_key(name, type_args);
        if key.is_empty() {
            return self.struct_id;
        }
        if let Some(id) = self.structs.get(&key) {
            return *id;
        }
        let id = TraceWriter::ensure_type_id(writer, TypeKind::Struct, &key);
        self.structs.insert(key, id);
        id
    }
}

/// Build a canonical type-table key for a (potentially generic) Move
/// struct.  Empty `type_args` returns the bare `name`; non-empty
/// arguments format as `name<arg0,arg1,...>` where each `argN` is the
/// recursively-formatted struct/primitive name from the trace JSON.
/// Unknown arg shapes fall back to the JSON's debug rendering so the
/// key remains stable and unique.
/// Peek the trace events to recover the first step that the converter
/// would emit: its file, line and column, resolved as the step loop in
/// `convert_events` resolves them.  Returns `None` when no Instruction
/// resolves to a source line via either the explicit `SourceMapResolver`
/// or the package's loaded `DebugInfo` (typically: synthetic hand-rolled
/// fixtures with no `build/` debug info and an empty resolver).
///
/// Used by `convert_events` to seed `TraceWriter::start` with the
/// user-facing first position of the trace so the entry step lines up
/// with the variables that get written there — see the comment at the
/// call site for the GUI-test-stabilization rationale.
fn first_step<'a>(
    events: &[TraceEvent],
    source_map: &SourceMapResolver,
    debug_info: &'a DebugInfo,
    listings: &'a Listings,
    consult_debug_info: bool,
    source_path: &'a Path,
) -> Option<(&'a Path, u32, Option<u32>)> {
    // Walk the event stream while maintaining a minimal frame stack so
    // an `Instruction` is resolved against the *currently active*
    // function's binary_member_index (the Move VM's PC space is
    // per-function, so picking the wrong function would yield the
    // wrong line — or no mapping at all).
    let mut stack: Vec<FrameKey> = Vec::new();
    for event in events {
        match event {
            TraceEvent::OpenFrame { frame, .. } => {
                stack.push(FrameKey::of(frame));
            }
            TraceEvent::CloseFrame { .. } => {
                stack.pop();
            }
            TraceEvent::Instruction { pc, .. } => {
                let Some(top) = stack.last() else {
                    continue;
                };
                let function = top.function(debug_info);
                let line = if let Some((_, line)) = source_map.lookup(&top.module, *pc) {
                    line
                } else if consult_debug_info
                    && let Some(line) = function.and_then(|fi| fi.pc_to_line(*pc))
                {
                    line
                } else if let Some((path, line)) = listings.position(top, *pc) {
                    return Some((path, line, None));
                } else {
                    continue;
                };
                // The file and column the step loop gives this
                // instruction's step.
                let path = function
                    .and_then(|fi| fi.pc_path(*pc))
                    .or_else(|| top.source_path(debug_info))
                    .unwrap_or(source_path);
                let column = if consult_debug_info {
                    function.and_then(|fi| fi.pc_to_column(*pc))
                } else {
                    None
                };
                return Some((path, line, column));
            }
            _ => {}
        }
    }
    None
}

/// Identifies an open frame's code for debug-info lookups: the package
/// storage id that executed (`version_id`, empty in local unit-test
/// traces), the module name, and the function's index in the module.
struct FrameKey {
    /// Trace index at which the frame was opened (`Frame::frame_id`).
    frame_id: u64,
    package: String,
    /// The module's address as the trace names it (`Frame::module`).
    address: String,
    module: String,
    binary_member_index: u64,
}

impl FrameKey {
    fn of(frame: &crate::move_types::Frame) -> Self {
        Self {
            frame_id: frame.frame_id,
            package: frame.version_id.clone(),
            address: frame.module.address.clone(),
            module: frame.module.name.clone(),
            binary_member_index: frame.binary_member_index,
        }
    }

    fn function<'a>(&self, debug_info: &'a DebugInfo) -> Option<&'a FunctionDebugInfo> {
        debug_info.function_in(&self.package, &self.module, self.binary_member_index)
    }

    fn source_path<'a>(&self, debug_info: &'a DebugInfo) -> Option<&'a Path> {
        debug_info.module_source_path(&self.package, &self.module)
    }
}

/// A text the recording places steps on when the trace's frames have no
/// source position: per module, the instructions the trace shows, each
/// on its own line.  Nothing in it comes from anywhere but the trace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    /// Where the recording names it: relative to the recording's folder,
    /// `listings/<package>/<module>.listing`.
    pub path: std::path::PathBuf,
    pub text: String,
}

/// The listings of one recording and the line each `(frame, pc)` stands on.
#[derive(Default)]
struct Listings {
    files: Vec<Listing>,
    /// `(package, module, function index, pc)` -> (file index, line).
    lines: HashMap<(String, String, u64, u64), (usize, u32)>,
    /// `(package, module, function index)` -> (file index, line of its
    /// `fun` header).
    headers: HashMap<(String, String, u64), (usize, u32)>,
}

impl Listings {
    /// Lay out the functions of which no instruction the trace ran has a
    /// source position (`has_position`), per module.  A function with a
    /// position anywhere keeps its source; one of its instructions without
    /// a position is not listed.
    fn build(
        events: &[TraceEvent],
        has_position: impl Fn(&str, &FrameKey, u64) -> bool,
        known: impl Fn(&FrameKey) -> bool,
    ) -> Self {
        use std::collections::BTreeMap;
        // package -> module -> (function index -> (name, pc -> instruction))
        type Functions = BTreeMap<u64, (String, BTreeMap<u64, String>)>;
        let mut modules: BTreeMap<(String, String), Functions> = BTreeMap::new();
        let mut positioned: std::collections::HashSet<(String, String, u64)> =
            std::collections::HashSet::new();
        let mut stack: Vec<(FrameKey, String)> = Vec::new();
        for event in events {
            match event {
                TraceEvent::OpenFrame { frame, .. } => {
                    let key = FrameKey::of(frame);
                    // A function the debug info does not know is listed
                    // even when it runs no instruction: its header is
                    // where the values it records stand.
                    if !frame.is_native && !known(&key) {
                        modules
                            .entry((listing_package(&key), key.module.clone()))
                            .or_default()
                            .entry(key.binary_member_index)
                            .or_insert_with(|| (frame.function_name.clone(), BTreeMap::new()));
                    }
                    stack.push((key, frame.function_name.clone()));
                }
                TraceEvent::CloseFrame { .. } => {
                    stack.pop();
                }
                TraceEvent::Instruction {
                    pc, instruction, ..
                } => {
                    let Some((key, function)) = stack.last() else {
                        continue;
                    };
                    if has_position(&key.module, key, *pc) {
                        positioned.insert((
                            listing_package(key),
                            key.module.clone(),
                            key.binary_member_index,
                        ));
                        continue;
                    }
                    modules
                        .entry((listing_package(key), key.module.clone()))
                        .or_default()
                        .entry(key.binary_member_index)
                        .or_insert_with(|| (function.clone(), BTreeMap::new()))
                        .1
                        .entry(*pc)
                        .or_insert_with(|| instruction.clone());
                }
                _ => {}
            }
        }
        for ((package, module), functions) in modules.iter_mut() {
            functions.retain(|index, _| {
                !positioned.contains(&(package.clone(), module.clone(), *index))
            });
        }
        modules.retain(|_, functions| !functions.is_empty());
        let mut listings = Listings::default();
        for ((package, module), functions) in modules {
            let index = listings.files.len();
            let mut text = format!(
                "// {package}::{module}: the instructions this recording ran, as its trace names \
                 them.\n// The trace carries no source positions for this module.\n"
            );
            let mut line = 2u32;
            for (function_index, (name, instructions)) in functions {
                text.push_str(&format!("\nfun {}\n", listing_line(&name)));
                line += 2;
                listings.headers.insert(
                    (package.clone(), module.clone(), function_index),
                    (index, line),
                );
                for (pc, instruction) in instructions {
                    text.push_str(&format!("    {pc}: {}\n", listing_line(&instruction)));
                    line += 1;
                    listings.lines.insert(
                        (package.clone(), module.clone(), function_index, pc),
                        (index, line),
                    );
                }
            }
            // A module name is an identifier; anything else in it is
            // dropped so that the file stays inside its package's folder,
            // and the name then tells the modules apart by a hash.
            let clean: String = module
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            let file_name = distinct_name(
                if clean.is_empty() {
                    "_".to_string()
                } else {
                    clean.clone()
                },
                &module,
                &clean,
            );
            listings.files.push(Listing {
                path: Path::new("listings")
                    .join(&package)
                    .join(format!("{file_name}.listing")),
                text,
            });
        }
        listings
    }

    /// The listing position of `pc` in `key`'s function, if it has one.
    fn position(&self, key: &FrameKey, pc: u64) -> Option<(&Path, u32)> {
        let (file, line) = self.lines.get(&(
            listing_package(key),
            key.module.clone(),
            key.binary_member_index,
            pc,
        ))?;
        Some((self.files[*file].path.as_path(), *line))
    }

    /// The listing line of the `fun` header of `key`'s function.
    fn header(&self, key: &FrameKey) -> Option<(&Path, u32)> {
        let (file, line) = self.headers.get(&(
            listing_package(key),
            key.module.clone(),
            key.binary_member_index,
        ))?;
        Some((self.files[*file].path.as_path(), *line))
    }
}

/// Give the running frame its step on its function's header, when it has
/// none yet and its header is known.
fn step_on_header(
    writer: &mut dyn TraceWriter,
    frame_steps: &mut [(bool, Option<(std::path::PathBuf, u32)>)],
    stepped_paths: &mut std::collections::HashSet<std::path::PathBuf>,
) {
    if let Some((stepped @ false, Some((path, line)))) = frame_steps.last_mut() {
        TraceWriter::register_step_with_column(writer, path, Line(*line as i64), None);
        stepped_paths.insert(path.clone());
        *stepped = true;
    }
}

/// One line of a listing: a text from the trace with no line break in it.
fn listing_line(text: &str) -> String {
    text.replace(['\n', '\r'], " ")
}

/// The folder a module's listing goes in: the package that ran
/// (`version_id`), else the module's address, as letters and digits only
/// so that no name leaves `listings/`.
fn listing_package(key: &FrameKey) -> String {
    let id = if key.package.is_empty() {
        &key.address
    } else {
        &key.package
    };
    let raw = id.trim_start_matches("0x");
    let clean: String = raw.chars().filter(char::is_ascii_alphanumeric).collect();
    let name = if clean.is_empty() {
        "0".to_string()
    } else {
        format!("0x{clean}")
    };
    distinct_name(name, raw, &clean)
}

/// `name`, made from `raw` by dropping characters a file name may not
/// carry (leaving `clean`), with a short hash of `raw` added when anything
/// was dropped: two names that differ only in dropped characters get two
/// files.
fn distinct_name(name: String, raw: &str, clean: &str) -> String {
    use sha2::{Digest, Sha256};
    if raw == clean {
        return name;
    }
    let hash: String = Sha256::digest(raw.as_bytes())
        .iter()
        .take(4)
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("{name}_{hash}")
}

fn parameterised_struct_key(name: &str, type_args: &[serde_json::Value]) -> String {
    if type_args.is_empty() {
        return name.to_string();
    }
    let parts: Vec<String> = type_args.iter().map(format_type_arg).collect();
    format!("{name}<{}>", parts.join(","))
}

fn format_type_arg(arg: &serde_json::Value) -> String {
    if let Some(s) = arg.as_str() {
        return s.to_string();
    }
    if let Some(obj) = arg.as_object()
        && let Some(struct_obj) = obj.get("struct").and_then(|v| v.as_object())
    {
        let inner_name = struct_obj
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let inner_args: Vec<serde_json::Value> = struct_obj
            .get("type_args")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        return parameterised_struct_key(inner_name, &inner_args);
    }
    arg.to_string()
}

/// Encode a `u128` as its minimal big-endian unsigned-integer byte
/// representation — the canonical payload shape for
/// `ValueRecord::BigInt { b, negative: false, .. }`.  Leading zero
/// bytes are stripped so a small value packs to a few bytes; the
/// special case `0` returns a single `0` byte rather than an empty
/// slice so the magnitude survives a round trip.
fn u128_be_bytes_trimmed(v: u128) -> Vec<u8> {
    let bytes = v.to_be_bytes();
    let first_nonzero = bytes
        .iter()
        .position(|&b| b != 0)
        .unwrap_or(bytes.len() - 1);
    bytes[first_nonzero..].to_vec()
}

/// Compute the display name to register in the function table for a
/// frame.  Cross-module calls *within user code* (i.e. callee module
/// at address `0x0` whose name differs from the outer/toplevel
/// frame's module) qualify as `module::function_name` so a
/// `public(friend)` callee surfaces with its owning module preserved
/// across the boundary.  All other frames (toplevel, same-module
/// helpers, stdlib `0x1`/`0x2`/... natives) keep their bare
/// `function_name` to remain compatible with the M5–M8 fixtures'
/// function-table assertions.  See
/// `tests/test_full_coverage.rs::test_friend_visibility_test_via_ct_print_full`.
fn qualified_function_name(
    outer_module: Option<&str>,
    module: &crate::move_types::ModuleId,
    function_name: &str,
) -> String {
    let user_code_address = matches!(
        module.address.as_str(),
        "0x0" | "0x00" | "0000000000000000000000000000000000000000000000000000000000000000",
    );
    let cross_user_module = user_code_address
        && outer_module.is_some_and(|outer| outer != module.name && !module.name.is_empty());
    if cross_user_module {
        format!("{}::{}", module.name, function_name)
    } else {
        function_name.to_string()
    }
}

/// True when `address` is the account address `n`, in any of the forms
/// traces write it (`0x2`, `0x02`, 64 zero-padded hex digits, with or
/// without `0x`).
fn is_address(address: &str, n: u8) -> bool {
    normalize_address(address) == format!("{n:064x}")
}

/// The chain a trace was recorded on, judged from its first frame: every
/// Aptos user transaction opens with `0x1::transaction_validation`'s
/// prologue, a module Sui's framework does not have.
pub fn detect_chain(events: &[TraceEvent]) -> MoveChain {
    let first = events.iter().find_map(|event| match event {
        TraceEvent::OpenFrame { frame, .. } => Some(frame),
        _ => None,
    });
    match first {
        Some(frame)
            if is_address(&frame.module.address, 1)
                && frame.module.name == "transaction_validation" =>
        {
            MoveChain::Aptos
        }
        _ => MoveChain::Sui,
    }
}

/// The payload of the event a frame emits, when the frame is the chain's
/// event-emission function.
///
/// * Sui: `0x2::event::emit<T>(event)`.
/// * Aptos: the natives that store an event,
///   `0x1::event::write_module_event_to_store<T>(msg)` (module events,
///   called by `0x1::event::emit`) and
///   `0x1::event::write_to_event_store<T>(guid, count, msg)` (handle
///   events, called by `0x1::event::emit_event`).  The natives rather than
///   `emit` / `emit_event` are matched because every event passes through
///   exactly one of them, while matching the Move wrappers as well would
///   report each event twice.  The payload is the last parameter.
fn event_emit_payload(chain: MoveChain, frame: &crate::move_types::Frame) -> Option<&TraceValue> {
    if frame.module.name != "event" {
        return None;
    }
    match chain {
        MoveChain::Sui => (is_address(&frame.module.address, 2) && frame.function_name == "emit")
            .then(|| frame.parameters.first())
            .flatten(),
        MoveChain::Aptos => (is_address(&frame.module.address, 1)
            && matches!(
                frame.function_name.as_str(),
                "write_module_event_to_store" | "write_to_event_store"
            ))
        .then(|| frame.parameters.last())
        .flatten(),
    }
}

/// The role of a top-level frame in an Aptos user transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AptosPhase {
    /// `0x1::transaction_validation::*prologue*`.
    Prologue,
    /// A call the VM makes to build an entry function's argument, such as
    /// `0x1::object::address_to_object` for an `Object<T>` parameter.
    Argument,
    /// The transaction's entry function or script.
    Payload,
    /// `0x1::transaction_validation::*epilogue*`.
    Epilogue,
}

impl AptosPhase {
    pub fn label(self) -> &'static str {
        match self {
            AptosPhase::Prologue => "prologue",
            AptosPhase::Argument => "argument",
            AptosPhase::Payload => "payload",
            AptosPhase::Epilogue => "epilogue",
        }
    }
}

/// Classify the top-level frames of an Aptos transaction trace, by frame
/// id.  Frames of `0x1::transaction_validation` are the prologue and the
/// epilogue; of the others, the payload is the LAST, because the VM
/// constructs the entry function's arguments (each a top-level call of
/// its own) before it calls the entry function.
pub fn aptos_transaction_phases(events: &[TraceEvent]) -> HashMap<u64, AptosPhase> {
    let mut phases = HashMap::new();
    let mut depth = 0usize;
    let mut payload = None;
    for event in events {
        match event {
            TraceEvent::OpenFrame { frame, .. } => {
                if depth == 0 {
                    let phase = if is_address(&frame.module.address, 1)
                        && frame.module.name == "transaction_validation"
                    {
                        if frame.function_name.contains("epilogue") {
                            AptosPhase::Epilogue
                        } else {
                            AptosPhase::Prologue
                        }
                    } else {
                        payload = Some(frame.frame_id);
                        AptosPhase::Argument
                    };
                    phases.insert(frame.frame_id, phase);
                }
                depth += 1;
            }
            TraceEvent::CloseFrame { .. } => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    if let Some(id) = payload {
        phases.insert(id, AptosPhase::Payload);
    }
    phases
}

/// An Aptos function id as the Aptos CLI prints it: the module address in
/// short form for the special addresses `0x0`..`0xf` and in full (64 hex
/// digits) otherwise, then `::module::function`.
pub fn aptos_function_id(module: &crate::move_types::ModuleId, function_name: &str) -> String {
    let full = normalize_address(&module.address);
    let trimmed = full.trim_start_matches('0');
    let address = if trimmed.len() <= 1 {
        format!("0x{}", if trimmed.is_empty() { "0" } else { trimmed })
    } else {
        format!("0x{full}")
    };
    format!("{address}::{}::{function_name}", module.name)
}

/// Render the typed payload of a `sui::event::emit<T>(payload)` call
/// into a single JSON-string snippet that ct-print --full surfaces in
/// the `text` field of the resulting `TraceLogEvent`.  The output is
/// shaped as `{"struct":"<name>","fields":{<name>:<value>,...}}` so
/// downstream consumers can recover the event's struct name + field
/// map without re-parsing a printed form.  Non-struct payloads (the
/// type system forbids them today, but we are defensive) surface as a
/// bare `{"payload":"<debug>"}` object.
fn render_move_event_payload(value: &SerializableMoveValue) -> String {
    match value {
        SerializableMoveValue::Struct { value: content } => {
            let struct_name = content
                .type_
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let mut fields = serde_json::Map::new();
            for (fname, fval) in &content.fields {
                fields.insert(fname.clone(), move_value_to_json(fval));
            }
            let mut root = serde_json::Map::new();
            root.insert("struct".to_string(), serde_json::Value::String(struct_name));
            root.insert("fields".to_string(), serde_json::Value::Object(fields));
            serde_json::Value::Object(root).to_string()
        }
        other => {
            let mut root = serde_json::Map::new();
            root.insert("payload".to_string(), move_value_to_json(other));
            serde_json::Value::Object(root).to_string()
        }
    }
}

/// Project a `SerializableMoveValue` into a `serde_json::Value` for the
/// `MoveEvent` TraceLogEvent metadata payload.  Strings/addresses/bools
/// surface as their JSON-native shape; numeric values surface as JSON
/// numbers (u64 stays as a number; u128 falls back to a string when it
/// exceeds the JSON safe-integer range).  Compound values recurse.
fn move_value_to_json(value: &SerializableMoveValue) -> serde_json::Value {
    use serde_json::Value as J;
    match value {
        SerializableMoveValue::U8 { value: v } => J::from(*v),
        SerializableMoveValue::U16 { value: v } => J::from(*v),
        SerializableMoveValue::U32 { value: v } => J::from(*v),
        SerializableMoveValue::U64 { value: v } => J::from(*v),
        SerializableMoveValue::U128 { value: v } => {
            if *v <= u64::MAX as u128 {
                J::from(*v as u64)
            } else {
                J::String(v.to_string())
            }
        }
        SerializableMoveValue::U256 { value: v } => J::String(v.clone()),
        SerializableMoveValue::I8 { value: v } => J::from(*v),
        SerializableMoveValue::I16 { value: v } => J::from(*v),
        SerializableMoveValue::I32 { value: v } => J::from(*v),
        SerializableMoveValue::I64 { value: v } => J::from(*v),
        SerializableMoveValue::I128 { value: v } => match i64::try_from(*v) {
            Ok(small) => J::from(small),
            Err(_) => J::String(v.to_string()),
        },
        SerializableMoveValue::I256 { value: v } => J::String(v.clone()),
        SerializableMoveValue::Bool { value: v } => J::from(*v),
        SerializableMoveValue::Address { value: v } => J::String(v.clone()),
        SerializableMoveValue::Struct { value: content } => {
            let mut fields = serde_json::Map::new();
            for (fname, fval) in &content.fields {
                fields.insert(fname.clone(), move_value_to_json(fval));
            }
            let struct_name = content
                .type_
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let mut obj = serde_json::Map::new();
            obj.insert("struct".to_string(), J::String(struct_name.to_string()));
            obj.insert("fields".to_string(), J::Object(fields));
            J::Object(obj)
        }
        SerializableMoveValue::Vector { elements } => {
            J::Array(elements.iter().map(move_value_to_json).collect())
        }
        SerializableMoveValue::Variant(v) => {
            let mut obj = serde_json::Map::new();
            obj.insert("variant_type".to_string(), J::String(v.type_name()));
            if let Some(name) = &v.variant_name {
                obj.insert("variant".to_string(), J::String(name.clone()));
            }
            obj.insert("tag".to_string(), J::from(v.tag));
            obj.insert(
                "fields".to_string(),
                J::Array(
                    v.fields
                        .iter()
                        .map(|(_, f)| move_value_to_json(f))
                        .collect(),
                ),
            );
            J::Object(obj)
        }
    }
}

/// Render the abort code for the integer Move VM value popped immediately
/// before an `Effect::ExecutionError("ABORTED")`.  Returns the canonical
/// decimal representation Move source uses for `abort` codes (`u64`),
/// or `None` if the popped value is not a numeric scalar — in which case
/// the caller falls back to the bare `"ABORTED"` marker.
fn abort_code_from_value(value: &SerializableMoveValue) -> Option<String> {
    match value {
        SerializableMoveValue::U8 { value } => Some(value.to_string()),
        SerializableMoveValue::U16 { value } => Some(value.to_string()),
        SerializableMoveValue::U32 { value } => Some(value.to_string()),
        SerializableMoveValue::U64 { value } => Some(value.to_string()),
        SerializableMoveValue::U128 { value } => Some(value.to_string()),
        SerializableMoveValue::U256 { value } => Some(value.clone()),
        _ => None,
    }
}

/// Convert a `TraceValue` (the outer wrapper that distinguishes owned
/// runtime values from `&T` / `&mut T` borrows) into a CodeTracer
/// `ValueRecord`.
///
/// `TraceValue::RuntimeValue` unwraps to the underlying owned value via
/// [`convert_move_value`].  `TraceValue::ImmRef` / `TraceValue::MutRef`
/// surface as a typed `ValueRecord::Reference` carrying the pointee
/// (`dereferenced`) and a synthetic `address` derived from the borrow
/// `Location` so reference identity survives a round-trip through the
/// trace — the previous behaviour stripped the borrow wrapper via
/// `inner_value()` and the call_entry args silently rendered as the
/// pointee's printed snapshot, indistinguishable from owned values
/// (see `tests/test_full_coverage.rs::test_references_use_typed_reference_value_record`).
pub fn convert_trace_value(
    value: &TraceValue,
    type_ids: &mut TypeIds,
    writer: &mut dyn TraceWriter,
) -> ValueRecord {
    match value {
        TraceValue::RuntimeValue { value } => convert_move_value(value, type_ids, writer),
        TraceValue::ImmRef { location, snapshot } => {
            let dereferenced = convert_move_value(snapshot, type_ids, writer);
            ValueRecord::Reference {
                dereferenced: Box::new(dereferenced),
                address: synthetic_ref_address(location),
                mutable: false,
                type_id: type_ids.ref_id,
            }
        }
        TraceValue::MutRef { location, snapshot } => {
            let dereferenced = convert_move_value(snapshot, type_ids, writer);
            ValueRecord::Reference {
                dereferenced: Box::new(dereferenced),
                address: synthetic_ref_address(location),
                mutable: true,
                type_id: type_ids.mut_ref_id,
            }
        }
    }
}

/// Resolve a local-slot index to a human-readable name for the
/// currently-executing Move frame.
///
/// When the Move compiler's `<package_root>/build/<pkg>/debug_info/
/// <module>.json` sidecar is available for the active frame's
/// `(module_name, binary_member_index)`, the name comes straight from
/// the `function_map[idx].locals[slot]` entry — i.e. the source-level
/// identifier (with the compiler-internal `#scope#unique` suffix
/// stripped by [`crate::move_debug_info::strip_scope_suffix`]).
///
/// When the debug info is absent (synthetic NDJSON fixtures, or a
/// real fixture whose `build/` directory was pruned), the fallback is
/// the historical synthetic name `local_<slot>` that the recorder has
/// emitted since M2 — pinned by the `tests/test_comprehensive.rs` and
/// `tests/test_converter.rs` suites which feed hand-rolled NDJSON
/// without any package context.  This means the `local_<N>` shape
/// remains the contract for synthetic fixtures while real
/// `sui move test --trace-execution` captures get spec-correct names.
fn local_slot_name(frame: Option<&FrameKey>, debug_info: &DebugInfo, slot: u64) -> String {
    if let Some(frame) = frame
        && let Some(fn_dbg) = frame.function(debug_info)
        && let Some(name) = fn_dbg.slot_name(slot)
    {
        return name.to_string();
    }
    format!("local_{slot}")
}

/// Name the variable an `Effect::Read` / `Effect::Write` touches.
///
/// A local is named from the debug info of the frame that OWNS it — found
/// by the frame id the location carries, falling back to the running frame
/// when the id is not on the stack — because a callee writing through a
/// `&mut` touches its caller's local, not one of its own.  A storage
/// reference has no local name and is named `global_<trace index>`.
fn location_name(frame_stack: &[FrameKey], debug_info: &DebugInfo, location: &Location) -> String {
    match location.root() {
        RootLocation::Local {
            frame_id,
            local_index,
        } => {
            let owner = frame_stack
                .iter()
                .rev()
                .find(|k| k.frame_id == frame_id)
                .or(frame_stack.last());
            local_slot_name(owner, debug_info, local_index)
        }
        RootLocation::Global { trace_index } => format!("global_{trace_index}"),
    }
}

/// Derive a stable synthetic `u64` address for a reference borrowed
/// from a Move stack location.  The Move VM v3 trace format does not
/// expose raw runtime addresses, but every borrow points to a
/// `Location` that uniquely identifies the storage cell within the
/// invocation: a `(frame_id, local_index)` pair, optionally indexed
/// into a struct field.  We pack `frame_id` into the high 32 bits and
/// `local_index` into the low 32 bits so two borrows of the same local
/// surface the same `address`, while borrows of different locals (or
/// the same local across frames) get distinct values.  Indexed
/// borrows fold the field index into the low half via XOR — coarse
/// but sufficient to keep field-level borrows distinct from the
/// surrounding struct borrow without inventing addresses out of thin
/// air.
fn synthetic_ref_address(location: &Location) -> u64 {
    match location {
        Location::Local(frame_id, local_index) => (*frame_id << 32) | (*local_index & 0xffff_ffff),
        Location::Indexed(inner, field_index) => {
            synthetic_ref_address(inner) ^ ((*field_index & 0xffff_ffff) << 16)
        }
        // Frame ids are trace indices, which stay far below 2^30, so bit
        // 62 keeps a storage reference distinct from every local.  Bit 63
        // is avoided: readers decode the address as a signed 64-bit
        // integer.
        Location::Global(trace_index) => (1 << 62) | *trace_index,
    }
}

/// Convert a single `SerializableMoveValue` into a CodeTracer `ValueRecord`.
///
/// Compound Move values (`Struct`, `Vector`) emit typed
/// `ValueRecord::Struct` / `ValueRecord::Sequence` payloads carrying
/// recursively-converted children, so downstream consumers (ct-print,
/// frontend object inspector) can walk fields/elements rather than
/// re-parsing the historical printed-form fallback.  `&mut TypeIds` is
/// taken so per-struct-name `TypeId`s can be lazily registered against
/// `writer` as the converter discovers them — the `writer` argument is
/// required because `ensure_type_id` is the canonical FFI entry point
/// for type registration.
pub fn convert_move_value(
    value: &SerializableMoveValue,
    type_ids: &mut TypeIds,
    writer: &mut dyn TraceWriter,
) -> ValueRecord {
    match value {
        SerializableMoveValue::U8 { value: v } => ValueRecord::Int {
            i: *v as i64,
            type_id: type_ids.u8_id,
        },
        SerializableMoveValue::U16 { value: v } => ValueRecord::Int {
            i: *v as i64,
            type_id: type_ids.u16_id,
        },
        SerializableMoveValue::U32 { value: v } => ValueRecord::Int {
            i: *v as i64,
            type_id: type_ids.u32_id,
        },
        SerializableMoveValue::U64 { value: v } => {
            // u64 values up to i64::MAX fit in `ValueRecord::Int { i: i64 }`;
            // anything larger would silently wrap to a negative i64, so we
            // surface those as a BigInt with the canonical big-endian
            // unsigned-integer payload.  See
            // `tests/test_full_coverage.rs::test_boolean_and_integers_u128_overflow_uses_bigint`.
            if *v <= i64::MAX as u64 {
                ValueRecord::Int {
                    i: *v as i64,
                    type_id: type_ids.u64_id,
                }
            } else {
                ValueRecord::BigInt {
                    b: u128_be_bytes_trimmed(*v as u128),
                    negative: false,
                    type_id: type_ids.u64_id,
                }
            }
        }
        SerializableMoveValue::U128 { value: v } => {
            // u128 values up to i64::MAX fit in `ValueRecord::Int`; anything
            // larger MUST surface as a `BigInt` so downstream consumers see
            // the full magnitude.  Truncating to i64 silently loses the
            // high 64 bits and (for values > i64::MAX) flips the sign — see
            // `tests/test_full_coverage.rs::test_boolean_and_integers_u128_overflow_uses_bigint`.
            if *v <= i64::MAX as u128 {
                ValueRecord::Int {
                    i: *v as i64,
                    type_id: type_ids.u128_id,
                }
            } else {
                ValueRecord::BigInt {
                    b: u128_be_bytes_trimmed(*v),
                    negative: false,
                    type_id: type_ids.u128_id,
                }
            }
        }
        SerializableMoveValue::U256 { value: v } => ValueRecord::String {
            text: v.clone(),
            type_id: type_ids.u256_id,
        },
        SerializableMoveValue::I8 { value: v } => ValueRecord::Int {
            i: (*v).into(),
            type_id: type_ids.i8_id,
        },
        SerializableMoveValue::I16 { value: v } => ValueRecord::Int {
            i: (*v).into(),
            type_id: type_ids.i16_id,
        },
        SerializableMoveValue::I32 { value: v } => ValueRecord::Int {
            i: (*v).into(),
            type_id: type_ids.i32_id,
        },
        SerializableMoveValue::I64 { value: v } => ValueRecord::Int {
            i: *v,
            type_id: type_ids.i64_id,
        },
        // An i128 that fits in i64 is an `Int`; a wider one is a `BigInt`
        // carrying its magnitude and sign, as a u128 above i64 is.
        SerializableMoveValue::I128 { value: v } => match i64::try_from(*v) {
            Ok(i) => ValueRecord::Int {
                i,
                type_id: type_ids.i128_id,
            },
            Err(_) => ValueRecord::BigInt {
                b: u128_be_bytes_trimmed(v.unsigned_abs()),
                negative: *v < 0,
                type_id: type_ids.i128_id,
            },
        },
        // Decimal text, as `U256` is.
        SerializableMoveValue::I256 { value: v } => ValueRecord::String {
            text: v.clone(),
            type_id: type_ids.i256_id,
        },
        SerializableMoveValue::Bool { value: v } => ValueRecord::Bool {
            b: *v,
            type_id: type_ids.bool_id,
        },
        SerializableMoveValue::Address { value: v } => ValueRecord::String {
            text: v.clone(),
            type_id: type_ids.address_id,
        },
        SerializableMoveValue::Struct { value: content } => {
            // Extract the struct type name from the JSON value if present;
            // an empty name falls back to the generic `struct_id` so the
            // payload still surfaces as a typed `ValueRecord::Struct`.
            // Also pull `type_args` so phantom-type instantiations of the
            // same underlying struct (e.g. `TypedCoin<USD>` vs
            // `TypedCoin<EUR>`) register as distinct `TypeId`s — see
            // `TypeIds::ensure_parameterised_struct`.
            let type_name = content
                .type_
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let type_args: Vec<serde_json::Value> = content
                .type_
                .get("type_args")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let type_id = type_ids.ensure_parameterised_struct(writer, &type_name, &type_args);
            let field_values: Vec<ValueRecord> = content
                .fields
                .iter()
                .map(|(_, val)| convert_move_value(val, type_ids, writer))
                .collect();
            ValueRecord::Struct {
                field_values,
                type_id,
            }
        }
        SerializableMoveValue::Vector { elements } => {
            let elements: Vec<ValueRecord> = elements
                .iter()
                .map(|e| convert_move_value(e, type_ids, writer))
                .collect();
            ValueRecord::Sequence {
                elements,
                is_slice: false,
                type_id: type_ids.vector_id,
            }
        }
        SerializableMoveValue::Variant(v) => {
            // Emit a typed `ValueRecord::Variant { discriminator, contents,
            // type_id }` so downstream consumers (ct-print --full, frontend
            // object inspector) can walk the variant's payload structurally
            // instead of re-parsing the historical printed-form fallback
            // (`"Variant#1(42)"`).  The discriminator is the tag's decimal
            // string — prepending the `type_` (e.g.
            // `0x1::option::Option::Variant#1`) when it is non-empty so the
            // surface name is human-meaningful for Move 2024 enums and
            // `Option<T>`/`Result<T,E>` shapes.
            //
            // Contents are wrapped in a `ValueRecord::Struct` whose
            // `field_values` carry the recursively-converted variant
            // payload — Move variants are positional tuples in the trace
            // format (no field names), so we surface them as a Struct
            // with the variant's owned `type_id` so the variant *and*
            // its contents share the same type identity in the type
            // table.  This matches `ValueRecord::Variant`'s documented
            // shape ("contents: usually a Struct or a Tuple") and keeps
            // typed walks through `value["contents"]["field_values"]`
            // cheap for ct-print consumers.
            //
            // When the trace names the variant (upstream traces do), the
            // discriminator is `<Type>::<Variant>` (`Option::Some`); the tag
            // form remains for traces that carry only the tag.
            let type_name = v.type_name();
            let variant = v
                .variant_name
                .clone()
                .unwrap_or_else(|| format!("Variant#{}", v.tag));
            let discriminator = if type_name.is_empty() {
                variant
            } else {
                format!("{type_name}::{variant}")
            };
            let variant_type_id =
                type_ids.ensure_parameterised_struct(writer, &type_name, &v.type_args());
            let field_values: Vec<ValueRecord> = v
                .fields
                .iter()
                .map(|(_, f)| convert_move_value(f, type_ids, writer))
                .collect();
            let contents = ValueRecord::Struct {
                field_values,
                type_id: variant_type_id,
            };
            ValueRecord::Variant {
                discriminator,
                contents: Box::new(contents),
                type_id: variant_type_id,
            }
        }
    }
}

#[cfg(test)]
mod native_steps {
    use crate::move_debug_info::{DebugInfo, FunctionDebugInfo, ModuleDebugInfo};
    use codetracer_trace_types::TraceLowLevelEvent;
    use codetracer_trace_writer_nim::non_streaming_trace_writer::NonStreamingTraceWriter;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};

    #[test]
    fn a_native_the_debug_info_declares_still_has_no_step() {
        // The debug info knows `event::emit` (a native, declared on line 3)
        // and nothing else; emit records a value.
        let emit = FunctionDebugInfo {
            name: "emit".to_string(),
            locals: vec![],
            parameters: vec![],
            pc_to_line: HashMap::new(),
            pc_to_column: HashMap::new(),
            pc_to_path: HashMap::new(),
            definition_line: 3,
        };
        let event = ModuleDebugInfo {
            functions: HashMap::from([(0, emit)]),
            source_path: Some(PathBuf::from("/fw/event.move")),
            ..ModuleDebugInfo::default()
        };
        let trace = [
            r#"{"version":3}"#,
            r#"{"OpenFrame":{"frame":{"frame_id":1,"binary_member_index":0,"function_name":"f","module":{"address":"0x0","name":"m"},"type_instantiation":[],"parameters":[],"return_types":[],"locals_types":[],"is_native":false},"gas_left":1000}}"#,
            r#"{"Instruction":{"type_parameters":[],"pc":0,"gas_left":900,"instruction":"Call"}}"#,
            r#"{"OpenFrame":{"frame":{"frame_id":2,"binary_member_index":0,"function_name":"emit","module":{"address":"0x2","name":"event"},"type_instantiation":[],"parameters":[],"return_types":[],"locals_types":[],"is_native":true},"gas_left":1000}}"#,
            r#"{"Effect":{"Push":{"RuntimeValue":{"value":{"type":"U64","value":1}}}}}"#,
            r#"{"CloseFrame":{"frame_id":2,"return_":[],"gas_left":1}}"#,
            r#"{"Instruction":{"type_parameters":[],"pc":1,"gas_left":900,"instruction":"Ret"}}"#,
            r#"{"CloseFrame":{"frame_id":1,"return_":[],"gas_left":1}}"#,
        ]
        .join("\n");
        let mut writer = NonStreamingTraceWriter::new("m.move", &[]);
        super::convert_trace_into_writer_with_debug_info(
            trace.as_bytes(),
            Path::new("m.move"),
            DebugInfo::of_modules(vec![("event", event)]),
            &mut writer,
            super::ConverterOptions {
                resolve_pc_lines_from_debug_info: true,
                ..super::ConverterOptions::default()
            },
        )
        .unwrap();
        let mut paths = Vec::new();
        let mut steps = Vec::new();
        for e in &writer.events {
            match e {
                TraceLowLevelEvent::Path(p) if !paths.contains(p) => paths.push(p.clone()),
                TraceLowLevelEvent::Step(s) => steps.push(paths[s.path_id.0].clone()),
                _ => {}
            }
        }
        assert!(
            steps.iter().all(|p| p != Path::new("/fw/event.move")),
            "{steps:?}"
        );
        // CONTROL: the caller's steps are there.
        assert!(steps.iter().any(|p| p.ends_with("m.listing")), "{steps:?}");
    }
}

#[cfg(test)]
mod recording_files {
    use super::{CarriedText, recording_file_name, write_recording_files};
    use std::path::{Path, PathBuf};

    fn carried(path: &str, text: &str) -> CarriedText {
        CarriedText {
            path: PathBuf::from(path),
            text: text.to_string(),
        }
    }

    #[test]
    fn a_path_names_the_file_codetracer_looks_up() {
        assert_eq!(
            recording_file_name(Path::new("/home/a/pkg/sources/m.move")),
            Some(PathBuf::from("home/a/pkg/sources/m.move"))
        );
        assert_eq!(
            recording_file_name(Path::new("0x2/bytecode/./event.mvb")),
            Some(PathBuf::from("0x2/bytecode/event.mvb"))
        );
        // As CodeTracer's recordingName: `..` resolved as text, `\\` a
        // separator everywhere, drive and UNC roots dropped.
        assert_eq!(
            recording_file_name(Path::new("/p/app/../lib/a.move")),
            Some(PathBuf::from("p/lib/a.move"))
        );
        assert_eq!(recording_file_name(Path::new("../a.move")), None);
        assert_eq!(recording_file_name(Path::new("/a/../../b")), None);
        assert_eq!(
            recording_file_name(Path::new("C:\\a\\b.move")),
            Some(PathBuf::from("a/b.move"))
        );
        assert_eq!(
            recording_file_name(Path::new("\\\\host\\share\\a.move")),
            Some(PathBuf::from("host/share/a.move"))
        );
        assert_eq!(recording_file_name(Path::new("/")), None);
        assert_eq!(recording_file_name(Path::new("")), None);
        // A drive past the start, as `recordingName` refuses it, and a
        // `:` in any later part.
        assert_eq!(recording_file_name(Path::new("/C:/x/m.move")), None);
        assert_eq!(recording_file_name(Path::new("x/a:b.move")), None);
        assert_eq!(
            recording_file_name(Path::new("C:/x/m.move")),
            Some(PathBuf::from("x/m.move"))
        );
    }

    #[test]
    fn texts_are_written_below_files_and_a_planted_parent_part_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("rec");
        std::fs::create_dir(&out).unwrap();
        write_recording_files(
            &out,
            &[
                carried("/src/pkg/sources/m.move", "module m {}\n"),
                carried("../../outside.move", "planted\n"),
            ],
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(out.join("files/src/pkg/sources/m.move")).unwrap(),
            "module m {}\n"
        );
        // Nothing for the planted name, inside or outside the recording.
        assert!(!dir.path().join("outside.move").exists());
        assert!(!out.join("outside.move").exists());
        let mut written = Vec::new();
        for entry in walkdir::WalkDir::new(out.join("files")) {
            let entry = entry.unwrap();
            if entry.file_type().is_file() {
                written.push(entry.path().strip_prefix(&out).unwrap().to_path_buf());
            }
        }
        assert_eq!(written, [PathBuf::from("files/src/pkg/sources/m.move")]);
    }

    #[test]
    fn a_second_run_replaces_what_the_first_carried() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("rec");
        std::fs::create_dir(&out).unwrap();
        write_recording_files(
            &out,
            &[
                carried("/p/a.move", "old\n"),
                carried("/p/gone.move", "x\n"),
            ],
        )
        .unwrap();
        write_recording_files(&out, &[carried("/p/a.move", "edited\n")]).unwrap();
        assert_eq!(
            std::fs::read_to_string(out.join("files/p/a.move")).unwrap(),
            "edited\n"
        );
        assert!(!out.join("files/p/gone.move").exists());
    }

    #[test]
    fn two_texts_for_one_name_are_both_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("rec");
        std::fs::create_dir(&out).unwrap();
        write_recording_files(
            &out,
            &[
                carried("/p/a.move", "one\n"),
                carried("/p/./a.move", "two\n"),
                carried("/p/b.move", "same\n"),
                carried("/p//b.move", "same\n"),
            ],
        )
        .unwrap();
        assert!(!out.join("files/p/a.move").exists());
        // CONTROL: equal texts under one name are carried once.
        assert_eq!(
            std::fs::read_to_string(out.join("files/p/b.move")).unwrap(),
            "same\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_files_folder_that_is_a_link_is_removed_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("rec");
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir(&out).unwrap();
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("keep"), "keep").unwrap();
        std::os::unix::fs::symlink(&elsewhere, out.join("files")).unwrap();
        write_recording_files(&out, &[carried("/p/a.move", "a\n")]).unwrap();
        assert_eq!(
            std::fs::read_to_string(elsewhere.join("keep")).unwrap(),
            "keep"
        );
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 1);
        assert!(
            std::fs::symlink_metadata(out.join("files"))
                .unwrap()
                .is_dir()
        );
        assert_eq!(
            std::fs::read_to_string(out.join("files/p/a.move")).unwrap(),
            "a\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn links_planted_in_an_old_files_folder_are_removed_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("rec");
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir_all(out.join("files")).unwrap();
        std::fs::create_dir(&elsewhere).unwrap();
        // A link where a folder of a name would go, and a link where a file
        // itself would go.
        std::os::unix::fs::symlink(&elsewhere, out.join("files/src")).unwrap();
        std::os::unix::fs::symlink(elsewhere.join("target"), out.join("files/top.move")).unwrap();
        write_recording_files(
            &out,
            &[
                carried("/src/m.move", "through a folder link\n"),
                carried("/top.move", "through a file link\n"),
            ],
        )
        .unwrap();
        assert_eq!(
            std::fs::read_dir(&elsewhere).unwrap().count(),
            0,
            "nothing written through a link"
        );
        assert!(
            std::fs::symlink_metadata(out.join("files/src"))
                .unwrap()
                .is_dir()
        );
        assert!(
            std::fs::symlink_metadata(out.join("files/top.move"))
                .unwrap()
                .is_file()
        );
        assert_eq!(
            std::fs::read_to_string(out.join("files/src/m.move")).unwrap(),
            "through a folder link\n"
        );
    }
}
