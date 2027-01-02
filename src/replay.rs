//! On-chain transaction replay pipeline.
//!
//! Orchestrates the process of replaying a Sui transaction and converting
//! the resulting trace into CodeTracer format.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use eyre::{Result, WrapErr, bail, eyre};
use serde::{Deserialize, Serialize};

use crate::converter;
use crate::move_debug_info::{self, DebugInfo, ReplayModuleRejection};
use crate::move_types::TraceEvent;
use crate::project_files::{Project, shown};
use crate::source_lookup::SourceLookup;

/// Identity of the transaction a kept `--replay-dir` holds.  Written
/// beside the artifacts so a later run can refuse a different network,
/// transaction or version instead of converting the wrong trace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayIdentity {
    pub network: String,
    pub transaction: String,
    pub version: String,
}

/// File name of [`ReplayIdentity`] beside a kept replay's artifacts.
pub const REPLAY_IDENTITY_FILE: &str = "replay.json";

/// Mark left beside the trace when a replay wrote a trace and then
/// failed, so the next run does not convert that rejected file.  The
/// file holds the [`ReplayIdentity`] of the run that failed.
pub const FAILED_TRACE_MARK: &str = "trace.json.failed";

/// Mark written before the chain tool starts and removed only after the
/// kept artifacts are complete.  An interrupted run leaves this file, so
/// the next run does not treat the folder as an older complete replay.
pub const IN_PROGRESS_MARK: &str = "replay.in-progress";

/// Configuration for replaying a transaction.
///
/// The output format is fixed to CTFS: the CodeTracer recorder CLI
/// convention requires recorders to write CTFS only.  Use
/// `ct print` (from `codetracer-trace-format-nim`) for human-readable
/// conversion of the produced bundle.
pub struct ReplayConfig {
    /// Network to replay against: `mainnet`, `testnet`, `devnet`, or a
    /// GraphQL service URL.  Passed to `sui replay --node`, which reads
    /// the transaction and the exact object versions it names from that
    /// network's GraphQL service (Sui's JSON-RPC was retired on public
    /// fullnodes in 2026).
    pub node: String,
    /// Transaction digest to replay.
    pub digest: String,
    /// Where `sui replay` writes its artifacts, kept after the run.  If it
    /// already holds `<digest>/trace.json.zst`, the transaction is not
    /// replayed again and the existing artifacts are converted.  `None`
    /// replays into a scratch directory that is removed afterwards.
    pub replay_dir: Option<PathBuf>,
    /// Refuse (by name, `TRACE-TOO-LARGE`) a trace that decompresses to more
    /// than this many bytes, before reading it into memory.
    pub max_trace_bytes: u64,
    /// The container's recording id: `None` lets the writer mint one; see
    /// [`derived_recording_id`] for the reproducible form.
    pub recording_id: Option<String>,
    /// Directory containing Move source files (optional).
    pub source_dir: Option<PathBuf>,
    /// Output directory for CodeTracer trace files.
    pub out_dir: PathBuf,
}

impl ReplayConfig {
    /// Create a config with sensible defaults.
    pub fn new(digest: String) -> Self {
        Self {
            node: "mainnet".to_string(),
            digest,
            replay_dir: None,
            max_trace_bytes: DEFAULT_MAX_TRACE_BYTES,
            recording_id: None,
            source_dir: None,
            out_dir: PathBuf::from("./ct-traces/"),
        }
    }
}

/// Replay a transaction and produce a CodeTracer trace.
///
/// Steps:
/// 1. Run `sui replay --trace --digest <DIGEST>` to produce a trace file
/// 2. Locate the trace file in the replay output directory
/// 3. Locate source code via `SourceLookup`
/// 4. Decompress and convert using `convert_trace()`
pub fn replay_transaction(config: &ReplayConfig) -> Result<()> {
    // The digest names a folder below the replay directory: a Sui digest is
    // base58, so anything else (`..`, `/`) is refused before it is a path.
    if config.digest.is_empty() || !config.digest.chars().all(|c| c.is_ascii_alphanumeric()) {
        bail!(
            "--digest {:?} is not a transaction digest (base58 letters and digits)",
            config.digest
        );
    }
    // Step 1: Run sui replay, unless the kept replay directory already
    // holds this transaction.  A scratch directory is removed when
    // `_scratch` drops, after the trace has been converted.
    let (base, _scratch) = match &config.replay_dir {
        Some(dir) => {
            fs::create_dir_all(dir)
                .wrap_err_with(|| format!("Failed to create {}", dir.display()))?;
            // Absolute, because `sui replay` runs with this directory as
            // its working directory and is handed `-o` of the same path.
            // A relative `--replay-dir` would otherwise be applied twice.
            let dir = fs::canonicalize(dir)
                .wrap_err_with(|| format!("Failed to resolve {}", dir.display()))?;
            (dir, None)
        }
        None => {
            let scratch = tempfile::Builder::new()
                .prefix(&format!("sui-replay-{}-", config.digest))
                .tempdir()
                .wrap_err("Failed to create replay output directory")?;
            (scratch.path().to_path_buf(), Some(scratch))
        }
    };
    let tx_dir = base.join(&config.digest);
    let replay = Project::of_replay(&base)?;
    if tx_dir.exists() {
        check_replay_file(&replay, &tx_dir)?;
    }
    let identity = ReplayIdentity {
        network: config.node.clone(),
        transaction: config.digest.clone(),
        version: config.digest.clone(),
    };
    let have_trace = tx_dir.join("trace.json.zst").is_file() || tx_dir.join("trace.json").is_file();
    let is_kept = kept_run_is_complete(&tx_dir) && have_trace;
    if is_kept {
        check_kept_identity(&tx_dir, &identity)?;
    } else {
        write_in_progress(&replay, &tx_dir, &identity)?;
        check_links_before_replay(&replay, &tx_dir)?;
        if let Err(err) = run_sui_replay(&config.node, &config.digest, &base) {
            if have_trace_in(&tx_dir) {
                write_failed_mark(&replay, &tx_dir, &identity)?;
            }
            return Err(err);
        }
        write_kept_identity(&replay, &tx_dir, &identity)?;
    }

    // Step 2: With explicit Move sources, convert against them (the
    // local-development workflow); otherwise convert against the
    // disassembly and debug info `sui replay` wrote for every package.
    // Both paths share the same size bound, empty-trace refusal and
    // recording id.
    let converted = match &config.source_dir {
        Some(dir) => {
            let trace_file = tx_dir.join("trace.json.zst");
            check_replay_file(&replay, &trace_file)?;
            convert_with_sources(
                &trace_file,
                std::slice::from_ref(dir),
                &config.out_dir,
                config.max_trace_bytes,
                config.recording_id.as_deref(),
                Some((&tx_dir, &replay)),
            )
        }
        None => convert_sui_replay_dir_in(
            &replay,
            &tx_dir,
            &config.out_dir,
            config.max_trace_bytes,
            config.recording_id.as_deref(),
        )
        .map(|_| ()),
    };
    converted?;
    warn_if_forked(&tx_dir);
    if !is_kept {
        clear_run_marks(&replay, &tx_dir, &identity);
    }
    Ok(())
}

/// Refuse a trace or a transaction's folder behind a link.
pub(crate) fn check_replay_file(replay: &Project, path: &Path) -> Result<()> {
    replay.check(path).map_err(|e| {
        eyre!(
            "{} is not used: {e}; --replay-dir can name the folder it is in",
            shown(path)
        )
    })
}

/// `sui replay` writes over what an earlier run left and can follow a link
/// in its place, so there is none when it starts.  A link in the place of a
/// file the recorder writes itself afterwards ([`write_kept_file`]) is
/// replaced then; the in-progress mark has been written already.
fn check_links_before_replay(replay: &Project, tx_dir: &Path) -> Result<()> {
    let own = [REPLAY_IDENTITY_FILE, FAILED_TRACE_MARK];
    for entry in walkdir::WalkDir::new(tx_dir) {
        let entry = entry.wrap_err_with(|| format!("Failed to read {}", tx_dir.display()))?;
        let is_own = entry.depth() == 1 && own.iter().any(|name| entry.file_name() == *name);
        if entry.path_is_symlink() && !is_own {
            check_replay_file(replay, entry.path())?;
        }
    }
    Ok(())
}

/// `sui replay` exits 0 when its re-execution's effects differ from the
/// chain's, and writes `forked_transaction_effects…` beside the trace.
/// The recording then shows what the replay computed, not what the chain
/// recorded, so say so.
fn warn_if_forked(tx_dir: &Path) {
    let forked = fs::read_dir(tx_dir)
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("forked_transaction_effects")
        });
    if forked {
        eprintln!(
            "[codetracer-move-recorder] warning: `sui replay` computed effects that differ \
             from the chain's (forked_transaction_effects in {}); the recording shows the \
             replay's execution",
            tx_dir.display()
        );
    }
}

/// Compare a kept folder's identity with the transaction that was asked
/// for.  A folder that has no identity file is accepted with a warning.
pub fn check_kept_identity(dir: &Path, asked: &ReplayIdentity) -> Result<()> {
    let path = dir.join(REPLAY_IDENTITY_FILE);
    if !path.is_file() {
        eprintln!(
            "[codetracer-move-recorder] warning: {} has no {REPLAY_IDENTITY_FILE}; \
             reusing the kept artifacts without checking network, transaction and version",
            dir.display()
        );
        return Ok(());
    }
    let kept: ReplayIdentity = Project::of_replay(dir)?
        .read_json(&path)
        .map_err(|e| eyre!("{} is not a replay identity: {e}", shown(&path)))?;
    if kept != *asked {
        bail!(
            "kept replay directory {} holds network={} transaction={} version={}, \
             but this run asked for network={} transaction={} version={}",
            dir.display(),
            kept.network,
            kept.transaction,
            kept.version,
            asked.network,
            asked.transaction,
            asked.version
        );
    }
    Ok(())
}

fn have_trace_in(dir: &Path) -> bool {
    dir.join("trace.json.zst").is_file() || dir.join("trace.json").is_file()
}

/// A kept folder is complete when no in-progress or failed mark remains.
pub fn kept_run_is_complete(dir: &Path) -> bool {
    !dir.join(IN_PROGRESS_MARK).is_file() && !dir.join(FAILED_TRACE_MARK).is_file()
}

/// Write the in-progress mark, holding the identity of this run.  `dir` is
/// the transaction's folder in `replay`; it is made if it is missing.
pub fn write_in_progress(replay: &Project, dir: &Path, identity: &ReplayIdentity) -> Result<()> {
    write_identity(replay, &dir.join(IN_PROGRESS_MARK), identity)
}

fn write_identity(replay: &Project, path: &Path, identity: &ReplayIdentity) -> Result<()> {
    let text =
        serde_json::to_string_pretty(identity).wrap_err("Failed to encode replay identity")?;
    write_kept_file(replay, path, text.as_bytes())
}

/// Write a file of the replay's folder ([`Project::write`]).
pub(crate) fn write_kept_file(replay: &Project, path: &Path, bytes: &[u8]) -> Result<()> {
    replay
        .write(path, bytes)
        .map_err(|e| eyre!("Failed to write {}: {e}", shown(path)))
}

/// Record that this run failed after the chain tool wrote a trace.
pub fn write_failed_mark(replay: &Project, dir: &Path, identity: &ReplayIdentity) -> Result<()> {
    write_identity(replay, &dir.join(FAILED_TRACE_MARK), identity)
}

/// Remove the in-progress and failed marks after a successful run of
/// `own`.  When the in-progress mark is another transaction's by now, its
/// run is writing in the folder, and the marks stay.
pub fn clear_run_marks(replay: &Project, dir: &Path, own: &ReplayIdentity) {
    let mark = dir.join(IN_PROGRESS_MARK);
    let running = replay.read_json::<ReplayIdentity>(&mark);
    if !running.is_ok_and(|running| running == *own) {
        return;
    }
    let _ = fs::remove_file(mark);
    let _ = fs::remove_file(dir.join(FAILED_TRACE_MARK));
}

/// The identity stored in a failed-trace mark, when the mark is present.
pub fn failed_mark_identity(dir: &Path) -> Result<Option<ReplayIdentity>> {
    let path = dir.join(FAILED_TRACE_MARK);
    if !path.is_file() {
        return Ok(None);
    }
    let identity: ReplayIdentity = Project::of_replay(dir)?.read_json(&path).map_err(|e| {
        eyre!(
            "{} does not record the transaction of the failed run: {e}",
            shown(&path)
        )
    })?;
    Ok(Some(identity))
}

/// Write [`ReplayIdentity`] beside the artifacts in `dir`.
pub fn write_kept_identity(replay: &Project, dir: &Path, identity: &ReplayIdentity) -> Result<()> {
    write_identity(replay, &dir.join(REPLAY_IDENTITY_FILE), identity)
}

/// What converting a `sui replay` directory loaded and refused.
#[derive(Debug)]
pub struct ReplayConversion {
    /// Modules whose debug info was loaded and validated.
    pub modules_loaded: usize,
    /// Modules whose debug info was refused, with the reason.
    pub modules_rejected: Vec<ReplayModuleRejection>,
}

/// Convert the artifacts `sui replay --trace` wrote for one transaction
/// (`<replay_out>/<digest>/`) into a CTFS bundle in `out_dir`.
///
/// Every package the execution entered is resolved by the storage id the
/// trace records for each frame, so a step lands on the disassembly of
/// the module version that actually ran.  Refused modules are reported on
/// stderr and returned; their frames keep values and calls but have no
/// line mapping.
pub fn convert_sui_replay_dir(tx_dir: &Path, out_dir: &Path) -> Result<ReplayConversion> {
    convert_sui_replay_dir_bounded(tx_dir, out_dir, DEFAULT_MAX_TRACE_BYTES, None)
}

/// A recording id that is a function of the transaction, so two conversions
/// of the same replay are byte-identical: a UUIDv7 (RFC 9562 §5.7) whose
/// 48-bit timestamp is `time_ms` (the checkpoint's timestamp, which the caller
/// knows and the replay artifacts do not carry) and whose remaining bits are
/// taken from the SHA-256 of the digest's text. The same layout
/// codetracer-evm-recorder uses for `--recording-id derive`.
pub fn derived_recording_id(time_ms: u64, digest: &str) -> String {
    use sha2::{Digest, Sha256};
    let h = Sha256::digest(digest.as_bytes());
    let ms = time_ms & 0xFFFF_FFFF_FFFF;
    let mut b = [0u8; 16];
    b[..6].copy_from_slice(&ms.to_be_bytes()[2..]);
    b[6] = 0x70 | (h[0] & 0x0f);
    b[7] = h[1];
    b[8] = 0x80 | (h[2] & 0x3f);
    b[9..].copy_from_slice(&h[3..10]);
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

/// [`convert_sui_replay_dir`] with an explicit bound on the decompressed
/// trace size.  The converter holds the whole trace in memory, and a single
/// mainnet transaction's trace can decompress to tens of gigabytes (every
/// event carries full snapshots of the values it touches): one at checkpoint
/// 28,845,373 is 4 GB compressed and ~79 GB decompressed, and reading it drove
/// the process to 24 GB resident before it was killed.  The size is measured
/// by streaming the decompression into a counter, so the refusal itself
/// holds nothing.
pub fn convert_sui_replay_dir_bounded(
    tx_dir: &Path,
    out_dir: &Path,
    max_trace_bytes: u64,
    recording_id: Option<&str>,
) -> Result<ReplayConversion> {
    let replay = Project::of_replay(tx_dir)?;
    convert_sui_replay_dir_in(&replay, tx_dir, out_dir, max_trace_bytes, recording_id)
}

/// The same for a transaction's folder in `replay`, the folder the user
/// named.
fn convert_sui_replay_dir_in(
    replay: &Project,
    tx_dir: &Path,
    out_dir: &Path,
    max_trace_bytes: u64,
    recording_id: Option<&str>,
) -> Result<ReplayConversion> {
    let trace_file = tx_dir.join("trace.json.zst");
    check_replay_file(replay, &trace_file)?;
    convert_replay_trace(
        &trace_file,
        out_dir,
        max_trace_bytes,
        recording_id,
        || {
            DebugInfo::from_sui_replay_dir_in(tx_dir, replay)
                .wrap_err_with(|| format!("Failed to read replay directory: {}", tx_dir.display()))
        },
        converter::ConverterOptions::default(),
        "transaction.mvb",
    )
}

/// Convert one replayed transaction's trace into a CTFS bundle in
/// `out_dir`, with the debug info `load_debug_info` reads from the replay's
/// artifacts.  Shared by the Sui and Aptos replay paths: the trace is
/// bounded and checked for events before it is read, refused modules are
/// reported on stderr and returned, and the bundle is written to a staging
/// directory first so a failure leaves nothing that looks like a
/// recording.  `fallback_source` is the relative primary path used when
/// the first frame's module has no loaded disassembly.
pub(crate) fn convert_replay_trace(
    trace_file: &Path,
    out_dir: &Path,
    max_trace_bytes: u64,
    recording_id: Option<&str>,
    load_debug_info: impl FnOnce() -> Result<(DebugInfo, Vec<ReplayModuleRejection>)>,
    options: converter::ConverterOptions,
    fallback_source: &str,
) -> Result<ReplayConversion> {
    if let Some(size) = decompressed_size_over(trace_file, max_trace_bytes)? {
        bail!(
            "{TRACE_TOO_LARGE}: {} decompresses to more than {max_trace_bytes} bytes \
             (counted {size} before stopping); the converter holds a trace in memory, so it \
             is refused rather than read. Raise --max-trace-bytes to convert it anyway.",
            trace_file.display()
        );
    }
    let trace_data = read_trace_file(trace_file)?;
    if trace_event_count(&trace_data) == 0 {
        // Sui protocol versions before 38 run on execution layers without
        // trace hooks (`sui-execution/v0`..`v2`); `sui replay` re-executes
        // such a transaction successfully and writes a trace that is only
        // the version header.  Converting it would produce a bundle that
        // looks recorded and contains nothing, so it is refused by name.
        bail!(
            "{NO_TRACE_EVENTS}: {} holds no trace events (the execution layer that ran \
             this transaction emits none; on Sui mainnet, protocol versions before 38)",
            trace_file.display()
        );
    }
    let (debug_info, rejected) = load_debug_info()?;
    for rejection in &rejected {
        eprintln!("[codetracer-move-recorder] debug info refused: {rejection:?}");
    }

    // The primary path names the bundle and anchors the entry step: the
    // disassembly of the first frame's module, when it was loaded.
    // A block of non-Move commands only has no first module; its primary path is then
    // the RELATIVE `transaction.mvb`, which names no file and no host directory.
    let first_source = first_frame_source(&trace_data, &debug_info);
    let mut options = options;
    // Its text, if it has one, came with the debug info.
    options.primary_names_no_file = true;
    let source_path = first_source.unwrap_or_else(|| PathBuf::from(fallback_source));

    fs::create_dir_all(out_dir)
        .wrap_err_with(|| format!("Failed to create output directory: {}", out_dir.display()))?;
    converter::check_recording_files_replaceable(out_dir)?;
    let modules_loaded = debug_info.module_count();
    // Convert into a sibling scratch directory and move the result into
    // `out_dir` only when conversion succeeded, so a failure part-way leaves
    // no container behind that a caller could mistake for a recording.
    let staging = tempfile::Builder::new()
        .prefix(".partial-")
        .tempdir_in(out_dir)
        .wrap_err("Failed to create a staging directory")?;
    converter::convert_trace_with_debug_info(
        &trace_data,
        &source_path,
        debug_info,
        staging.path(),
        options,
        recording_id,
    )?;
    // The new recording's files/ replaces one an earlier run left.
    converter::remove_recording_files(&out_dir.join("files"))?;
    for entry in fs::read_dir(staging.path())? {
        let entry = entry?;
        fs::rename(entry.path(), out_dir.join(entry.file_name()))?;
    }
    eprintln!("Trace files written to {}", out_dir.display());
    Ok(ReplayConversion {
        modules_loaded,
        modules_rejected: rejected,
    })
}

/// Default bound on a trace's decompressed size: well above the largest
/// mainnet trace measured to convert (5.5 GB) and well below what a
/// workstation can hold alongside the parsed events.
pub const DEFAULT_MAX_TRACE_BYTES: u64 = 16 << 30;

/// Stable token that starts the error for a trace over the size bound.
pub const TRACE_TOO_LARGE: &str = "TRACE-TOO-LARGE";

/// `Some(counted)` when `trace_file` decompresses to more than `limit` bytes,
/// `None` when it fits.  Streams the decompression into a counting sink and
/// stops at `limit + 1`, so nothing is held.
fn decompressed_size_over(trace_file: &Path, limit: u64) -> Result<Option<u64>> {
    let file = fs::File::open(trace_file)
        .wrap_err_with(|| format!("Failed to open trace file: {}", trace_file.display()))?;
    let counted = if trace_file.extension().is_some_and(|ext| ext == "zst") {
        let decoder = zstd::Decoder::new(file).wrap_err("Failed to create zstd decoder")?;
        std::io::copy(&mut decoder.take(limit + 1), &mut std::io::sink())
    } else {
        std::io::copy(&mut file.take(limit + 1), &mut std::io::sink())
    }
    .wrap_err("Failed to measure the trace")?;
    Ok((counted > limit).then_some(counted))
}

/// Stable token that starts the error for a trace with no events, so a
/// caller driving the CLI can tell this refusal from a failure.
pub const NO_TRACE_EVENTS: &str = "NO-TRACE-EVENTS";

/// Number of non-empty lines after the version header.
fn trace_event_count(trace_data: &[u8]) -> usize {
    String::from_utf8_lossy(trace_data)
        .lines()
        .skip(1)
        .filter(|line| !line.trim().is_empty())
        .count()
}

/// The disassembly path of the module the first `OpenFrame` runs in.
fn first_frame_source(trace_data: &[u8], debug_info: &DebugInfo) -> Option<PathBuf> {
    let text = std::str::from_utf8(trace_data).ok()?;
    text.lines()
        .skip(1)
        .filter_map(|line| serde_json::from_str::<TraceEvent>(line).ok())
        .find_map(|event| match event {
            TraceEvent::OpenFrame { frame, .. } => {
                let package = if frame.version_id.is_empty() {
                    frame.module.address.as_str()
                } else {
                    frame.version_id.as_str()
                };
                Some(
                    debug_info
                        .module_source_path(package, &frame.module.name)?
                        .to_path_buf(),
                )
            }
            _ => None,
        })
}

/// Read a trace file, decompressing it when it is `.zst`.
pub(crate) fn read_trace_file(trace_file: &Path) -> Result<Vec<u8>> {
    let raw_bytes = fs::read(trace_file)
        .wrap_err_with(|| format!("Failed to read trace file: {}", trace_file.display()))?;
    if trace_file.extension().is_some_and(|ext| ext == "zst") {
        let mut decoder =
            zstd::Decoder::new(raw_bytes.as_slice()).wrap_err("Failed to create zstd decoder")?;
        let mut decompressed = Vec::new();
        decoder
            .read_to_end(&mut decompressed)
            .wrap_err("Failed to decompress zstd trace file")?;
        Ok(decompressed)
    } else {
        Ok(raw_bytes)
    }
}

/// Process an existing trace file through the replay pipeline.
///
/// This skips the `sui replay` step and directly processes a trace file.
/// Useful for testing and for cases where the trace file already exists.
///
/// The output format is fixed to CTFS: the CodeTracer recorder CLI
/// convention requires recorders to write CTFS only.
pub fn replay_from_existing_trace(
    trace_file: &Path,
    search_dirs: &[PathBuf],
    out_dir: &Path,
) -> Result<()> {
    replay_from_existing_trace_bounded(
        trace_file,
        search_dirs,
        out_dir,
        DEFAULT_MAX_TRACE_BYTES,
        None,
        None,
    )
}

/// [`replay_from_existing_trace`] with the same size bound and recording id
/// the disassembly path uses.  `replay_dir` is the directory `sui replay`
/// wrote for this transaction; its bytecode is what a local module must
/// match before its source is used.
pub fn replay_from_existing_trace_bounded(
    trace_file: &Path,
    search_dirs: &[PathBuf],
    out_dir: &Path,
    max_trace_bytes: u64,
    recording_id: Option<&str>,
    replay_dir: Option<&Path>,
) -> Result<()> {
    let replay = match replay_dir.filter(|dir| dir.is_dir()) {
        Some(dir) => Some((dir, Project::of_replay(dir)?)),
        None => None,
    };
    convert_with_sources(
        trace_file,
        search_dirs,
        out_dir,
        max_trace_bytes,
        recording_id,
        replay.as_ref().map(|(dir, project)| (*dir, project)),
    )
}

/// `replay` is the transaction's folder, in the folder the user named.
fn convert_with_sources(
    trace_file: &Path,
    search_dirs: &[PathBuf],
    out_dir: &Path,
    max_trace_bytes: u64,
    recording_id: Option<&str>,
    replay: Option<(&Path, &Project)>,
) -> Result<()> {
    convert_replay_trace(
        trace_file,
        out_dir,
        max_trace_bytes,
        recording_id,
        || bind_source_dir(search_dirs, replay),
        converter::ConverterOptions::default(),
        "transaction.mvb",
    )
    .map(|_| ())
}

/// Load the disassembly `sui replay` wrote, then overlay a local source
/// module only when its bytecode is the bytecode that ran.
///
/// A first publish still says `0x0` in the build folder and an upgrade's
/// `version_id` is a new storage id, so addresses cannot decide.  A local
/// module is accepted for a replayed one when the names are equal and the
/// two disassemblies have the same function table (index and name) and the
/// same instruction at every position: the local `.mv` is disassembled
/// with `sui move disassemble` and compared with the `.mvb` `sui replay`
/// wrote, local names set aside (the chain's bytecode keeps none).
///
/// When two local modules fit one replayed module, neither is used: the
/// source is not certain, and both are named.  A module no local source
/// fits stays on its disassembly, and is named when a local module of
/// that name exists.
fn bind_source_dir(
    search_dirs: &[PathBuf],
    replay: Option<(&Path, &Project)>,
) -> Result<(DebugInfo, Vec<ReplayModuleRejection>)> {
    let Some((replay_dir, project)) = replay.filter(|(dir, _)| dir.is_dir()) else {
        // Without the replay's bytecode nothing can be proved to be the
        // code that ran, so no local source is used.
        eprintln!(
            "[codetracer-move-recorder] warning: no `sui replay` folder to compare the \
             sources with; no step is placed on a local source"
        );
        return Ok((DebugInfo::empty(), Vec::new()));
    };
    let (mut debug, rejected) = DebugInfo::from_sui_replay_dir_in(replay_dir, project)
        .wrap_err_with(|| {
            format!(
                "Failed to read the replay disassembly in {}",
                replay_dir.display()
            )
        })?;
    let sources = move_debug_info::source_modules_from_dirs(search_dirs);
    let replayed: Vec<(String, String)> = debug
        .package_modules()
        .map(|(key, _)| key.clone())
        .collect();
    let mut local_shapes: std::collections::HashMap<
        PathBuf,
        Option<move_debug_info::BytecodeShape>,
    > = std::collections::HashMap::new();
    let mut matched = Vec::new();
    for (package, name) in replayed {
        let same_name: Vec<_> = sources.iter().filter(|s| s.name == name).collect();
        if same_name.is_empty() {
            continue;
        }
        let mvb = replay_dir
            .join(format!("0x{package}"))
            .join("bytecode")
            .join(format!("{name}.mvb"));
        let module = format!("0x{package}::{}", shown(Path::new(&name)));
        let Some(replay_shape) = project
            .read(&mvb)
            .ok()
            .and_then(|text| move_debug_info::BytecodeShape::of_disassembly(&text))
        else {
            eprintln!(
                "[codetracer-move-recorder] warning: {module}: {} is missing or \
                 unreadable, so no local source can be checked against it; recording its \
                 disassembly",
                shown(&mvb)
            );
            continue;
        };
        let mut fits = Vec::new();
        for source in &same_name {
            let Some(mv) = &source.bytecode else {
                eprintln!(
                    "[codetracer-move-recorder] warning: {module}: {} has no \
                     compiled module beside it to compare with the bytecode that ran; not used",
                    source.describe()
                );
                continue;
            };
            if source.unplaced_positions > 0 {
                eprintln!(
                    "[codetracer-move-recorder] warning: {module}: {} positions {} \
                     instructions in files its build no longer holds; not used",
                    source.describe(),
                    source.unplaced_positions
                );
                continue;
            }
            if !source.source_is_the_built_text {
                eprintln!(
                    "[codetracer-move-recorder] warning: {module}: {} is not the text \
                     it was built from (its SHA-256 differs from the build's); rebuild the \
                     package to use it; not used",
                    source.describe()
                );
                continue;
            }
            let shape = local_shapes
                .entry(mv.clone())
                .or_insert_with(|| disassemble_local_module(mv))
                .clone();
            match shape {
                None => eprintln!(
                    "[codetracer-move-recorder] warning: {module}: `sui move \
                     disassemble {}` failed; {} not used",
                    shown(mv),
                    source.describe()
                ),
                Some(shape) if shape == replay_shape => fits.push(*source),
                Some(_) => eprintln!(
                    "[codetracer-move-recorder] warning: {module}: {} is not the \
                     bytecode that ran (function table or instructions differ); recording its \
                     disassembly",
                    source.describe()
                ),
            }
        }
        match fits.as_slice() {
            [] => {}
            [only] => {
                debug.insert_package_module(&package, &name, only.info.clone());
                matched.push(module);
            }
            several => {
                let names: Vec<String> = several.iter().map(|s| s.describe()).collect();
                eprintln!(
                    "[codetracer-move-recorder] warning: {module}: the source is not \
                     certain, {} local modules equal the bytecode that ran: {}; recording its \
                     disassembly",
                    several.len(),
                    names.join(", ")
                );
            }
        }
    }
    if matched.is_empty() {
        eprintln!(
            "[codetracer-move-recorder] warning: --source-dir matched no module that ran; \
             recording the disassembly"
        );
    } else {
        eprintln!(
            "[codetracer-move-recorder] --source-dir: on local sources: {}",
            matched.join(", ")
        );
    }
    Ok((debug, rejected))
}

/// The bytecode shape of a locally compiled module, from `sui move
/// disassemble`; `None` when `sui` cannot disassemble it.
fn disassemble_local_module(mv: &Path) -> Option<move_debug_info::BytecodeShape> {
    // A copy alone in a scratch folder, so the disassembler finds no source
    // map beside it and names locals and type parameters as it does for
    // the chain's bytecode (`Arg0`, `loc0`, `Ty0`).
    let scratch = tempfile::Builder::new()
        .prefix("move-disassemble-")
        .tempdir()
        .ok()?;
    let alone = scratch.path().join(mv.file_name()?);
    fs::copy(mv, &alone).ok()?;
    let output = Command::new("sui")
        .args(["move", "disassemble"])
        .arg(&alone)
        .current_dir(scratch.path())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    move_debug_info::BytecodeShape::of_disassembly(&String::from_utf8_lossy(&output.stdout))
}

/// Run `sui replay --trace --digest <DIGEST> --node <NODE> -o <OUT>`, which
/// writes the transaction's artifacts to `<OUT>/<DIGEST>/`: the trace, the
/// transaction data and effects, and each entered package's bytecode,
/// disassembly and debug info.
fn run_sui_replay(node: &str, digest: &str, out: &Path) -> Result<()> {
    // Check that sui CLI is available.
    let sui_check = Command::new("sui").arg("--version").output();
    if sui_check.is_err() {
        bail!(
            "sui CLI not found. Please install the Sui CLI and ensure it is in your PATH.\n\
             See: https://docs.sui.io/build/install"
        );
    }

    fs::create_dir_all(out)
        .wrap_err_with(|| format!("Failed to create replay directory: {}", out.display()))?;
    let output = Command::new("sui")
        // `--overwrite`: a folder reached here is never reused (it is
        // marked unfinished or failed, or holds no trace), and `sui`
        // refuses to write over artifacts a previous run left.
        .args([
            "replay",
            "--trace",
            "--overwrite",
            "--digest",
            digest,
            "--node",
            node,
        ])
        .arg("-o")
        .arg(out)
        .current_dir(out)
        .output()
        .wrap_err("Failed to execute sui replay")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("pruned") || stderr.contains("not found") {
            bail!(
                "Transaction {digest} could not be replayed. It may have been pruned \
                 from the node or does not exist.\nNode: {node}\nError: {stderr}"
            );
        }
        bail!(
            "sui replay failed with exit code {:?}\nstderr: {}",
            output.status.code(),
            stderr
        );
    }

    if !out.join(digest).join("trace.json.zst").is_file() {
        bail!(
            "sui replay exited successfully but wrote no trace at {}; \
             is the sui binary built with the `tracing` feature?",
            out.join(digest).join("trace.json.zst").display()
        );
    }
    Ok(())
}

/// Find a trace file (`.json.zst` or `.json`) in the given directory.
///
/// Prefers `.json.zst` (compressed) over plain `.json`.
pub fn find_trace_file(dir: &Path) -> Result<PathBuf> {
    if !dir.exists() {
        return Err(eyre!(
            "Replay output directory does not exist: {}",
            dir.display()
        ));
    }

    let entries: Vec<_> = fs::read_dir(dir)
        .wrap_err_with(|| format!("Failed to read directory: {}", dir.display()))?
        .filter_map(|e| e.ok())
        .collect();

    // First, look for .json.zst files (compressed traces).
    for entry in &entries {
        let path = entry.path();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if name.ends_with(".json.zst") {
            return Ok(path);
        }
    }

    // Then, look for .json files.
    for entry in &entries {
        let path = entry.path();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if name.ends_with(".json") && !name.ends_with(".json.zst") {
            return Ok(path);
        }
    }

    Err(eyre!(
        "No trace file (.json.zst or .json) found in: {}",
        dir.display()
    ))
}

/// Find Move source files matching a module name in search directories.
pub fn find_source_files(module_name: &str, search_dirs: &[PathBuf]) -> Vec<PathBuf> {
    let lookup = SourceLookup::new(search_dirs.to_vec());
    match lookup.resolve(module_name) {
        Some(path) => vec![path],
        None => vec![],
    }
}
