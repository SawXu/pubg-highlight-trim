//! Full application lifecycle. A source probe is never represented as a completed scan.
use crate::{config::Config, output_files::OutputPaths, source_files};
use std::collections::{BTreeMap, HashMap};

/// Unified CLI exit codes.
pub const EXIT_SUCCESS: u8 = 0;
pub const EXIT_RUNTIME_ERROR: u8 = 1;
pub const EXIT_USAGE_ERROR: u8 = 2;
pub const EXIT_NO_MATCH: u8 = 3;
pub const EXIT_ALL_UNREADABLE: u8 = 4;
pub const EXIT_CANCELLED: u8 = crate::cancellation::EXIT_CODE_CANCELLED;

/// Classify the exit code of a normally completed run.
pub fn classify_exit_code(total: usize, included: usize, unreadable: usize) -> u8 {
    if total > 0 && unreadable == total {
        EXIT_ALL_UNREADABLE
    } else if included == 0 {
        EXIT_NO_MATCH
    } else {
        EXIT_SUCCESS
    }
}

/// Partition uncached scan candidates so identical content/config cache keys
/// within the same batch are scanned once and reused by subsequent sources.
#[derive(Debug, PartialEq, Eq)]
pub struct BatchScanPlan {
    pub primary_indices: Vec<usize>,
    pub followers_by_primary: BTreeMap<usize, Vec<usize>>,
}

pub fn plan_batch_scan_queue(entries: &[(usize, Option<&str>)]) -> BatchScanPlan {
    let mut primary_indices = Vec::new();
    let mut followers_by_primary = BTreeMap::<usize, Vec<usize>>::new();
    let mut first_by_key = HashMap::<&str, usize>::new();
    for &(index, key) in entries {
        if let Some(k) = key {
            if let Some(&primary) = first_by_key.get(k) {
                followers_by_primary.entry(primary).or_default().push(index);
                continue;
            }
            first_by_key.insert(k, index);
        }
        primary_indices.push(index);
    }
    BatchScanPlan {
        primary_indices,
        followers_by_primary,
    }
}
#[cfg(not(feature = "onnx"))]
pub fn run(c: Config) -> Result<u8, String> {
    let inputs = source_files::select(&c)?;
    OutputPaths::plan(&c, &inputs).map_err(|e| e.to_string())?;
    Err("This build has no ONNX OCR support; use the production Rust release or build with --features onnx. Media probing is not a successful scan.".into())
}
#[cfg(feature = "onnx")]
pub fn run(c: Config) -> Result<u8, String> {
    production::run(c)
}

/// Write a single line to `writer`, treating `BrokenPipe` as a graceful no-op
/// (`Ok(false)`) instead of panicking. Other I/O errors are returned as `Err`.
pub(crate) fn write_line_to<W: std::io::Write>(
    writer: &mut W,
    line: &str,
) -> std::io::Result<bool> {
    match writeln!(writer, "{line}") {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(false),
        Err(e) => Err(e),
    }
}

/// Write a single line to stdout without panicking on `BrokenPipe`.
pub fn write_stdout_line(line: &str) -> std::io::Result<bool> {
    let mut out = std::io::stdout().lock();
    write_line_to(&mut out, line)
}

#[cfg(any(feature = "onnx", test))]
#[derive(Debug, PartialEq, Eq)]
enum ScanWorkerOutcome<T> {
    Ok(T),
    Err(String),
    Panicked(String),
}

#[cfg(any(feature = "onnx", test))]
fn format_panic_payload(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

#[cfg(any(feature = "onnx", test))]
fn run_scan_workers<J, S, T, Init, Work, OnOutcome>(
    queue: &[(usize, J)],
    worker_count: usize,
    is_cancelled: impl Fn() -> bool + Sync,
    init_state: Init,
    work: Work,
    mut on_outcome: OnOutcome,
) where
    J: Sync,
    T: Send,
    Init: Fn() -> S + Sync,
    Work: Fn(&mut S, usize, &J) -> Result<T, String> + Sync,
    OnOutcome: FnMut(usize, ScanWorkerOutcome<T>),
{
    let workers = worker_count.min(queue.len());
    if workers == 0 {
        return;
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        for _ in 0..workers {
            let tx = tx.clone();
            let next = &next;
            let is_cancelled = &is_cancelled;
            let init_state = &init_state;
            let work = &work;
            scope.spawn(move || {
                let mut state: Option<S> = None;
                loop {
                    if is_cancelled() {
                        break;
                    }
                    let slot = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some((index, job)) = queue.get(slot) else {
                        break;
                    };
                    let outcome =
                        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            let worker_state = state.get_or_insert_with(init_state);
                            work(worker_state, *index, job)
                        })) {
                            Ok(Ok(value)) => ScanWorkerOutcome::Ok(value),
                            Ok(Err(error)) => ScanWorkerOutcome::Err(error),
                            Err(payload) => {
                                state = None;
                                ScanWorkerOutcome::Panicked(format!(
                                    "scan worker panicked: {}",
                                    format_panic_payload(payload.as_ref())
                                ))
                            }
                        };
                    if tx.send((*index, outcome)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);
        for (index, outcome) in rx {
            on_outcome(index, outcome);
        }
    });
}

#[cfg(feature = "onnx")]
mod production {
    use super::*;
    use crate::{
        media::{FfmpegTools, MediaError},
        persistent_cache,
        planning::{self, Detection, PlanningConfig},
        reports::{self, Phase, PhaseTimings, Record, Timing},
        scan_adapter::{self, EngineSettings},
        scanner,
        source_files::Source,
    };
    use serde::{Deserialize, Serialize};
    use serde_json::{json, Value};
    use std::{
        collections::{BTreeMap, HashMap},
        fs,
        path::PathBuf,
        sync::atomic::{AtomicUsize, Ordering},
        time::{Instant, SystemTime, UNIX_EPOCH},
    };
    #[derive(Clone, Default, Serialize, Deserialize)]
    struct ScanResult {
        #[serde(default)]
        provider: Option<Value>,
        duration: f64,
        probe_seconds: f64,
        source_seconds: f64,
        detections: Option<Vec<Detection>>,
        error: Option<String>,
        #[serde(default)]
        current_stats: Option<scanner::OcrRuntimeStats>,
        #[serde(default)]
        current_work: Option<scanner::ScanWork>,
    }
    /// Historical event-time snapshots only, not completed scan measurements.
    /// Old cache payloads cannot recover work after the last accepted event.
    #[derive(Default, Serialize)]
    struct HistoricalSnapshotTelemetry {
        sources: usize,
        sources_without_detection_telemetry: usize,
        probe_seconds_sum: f64,
        detect_seconds_sum: f64,
        ocr_predict_seconds_sum: f64,
        ocr_frame_seconds_sum: f64,
        refine_ocr_seconds_sum: f64,
        assist_ocr_seconds_sum: f64,
        ocr_requests: u64,
        ocr_successes: u64,
        ocr_skipped: u64,
        ocr_cache_hits: u64,
        refine_frames_snapshot: u64,
        assist_budget_used_snapshot: u64,
    }
    impl HistoricalSnapshotTelemetry {
        fn add(&mut self, r: &ScanResult) {
            self.sources += 1;
            let Some(d) = &r.detections else {
                self.sources_without_detection_telemetry += 1;
                return;
            };
            if d.is_empty() {
                self.sources_without_detection_telemetry += 1;
            }
            macro_rules! seconds {
                ($out:ident, $field:ident) => {
                    self.$out += d.iter().map(|d| d.$field).fold(0.0, f64::max);
                };
            }
            macro_rules! count {
                ($out:ident, $field:ident) => {
                    self.$out += d.iter().map(|d| d.$field as u64).max().unwrap_or(0);
                };
            }
            seconds!(detect_seconds_sum, detect_seconds);
            seconds!(ocr_predict_seconds_sum, ocr_seconds);
            seconds!(ocr_frame_seconds_sum, ocr_frame_seconds);
            seconds!(refine_ocr_seconds_sum, refine_ocr_seconds);
            seconds!(assist_ocr_seconds_sum, assist_ocr_seconds);
            count!(ocr_requests, ocr_requests);
            count!(ocr_successes, ocr_successes);
            count!(ocr_skipped, ocr_skipped);
            count!(ocr_cache_hits, ocr_cache_hits);
            count!(refine_frames_snapshot, ocr_refine_frames);
            count!(assist_budget_used_snapshot, assist_budget_used);
        }
    }
    #[derive(Serialize, Deserialize)]
    struct CachedScan {
        detections: Vec<Detection>,
        provider: Option<Value>,
    }
    struct PlannedTrim {
        sequence: usize,
        clip: planning::ClipPlan,
        output: Option<PathBuf>,
    }
    struct EncodedTrim {
        staged: crate::media_output::MediaOutput,
        encoder: String,
        encode_seconds: f64,
        probe_seconds: f64,
        started: Instant,
    }
    enum TrimWorkerError {
        ClipFailed(String),
        Fatal(String),
    }
    fn classify_media_error(e: MediaError) -> TrimWorkerError {
        match e {
            MediaError::Cancelled | MediaError::RuntimeUnavailable(_) | MediaError::Io(_) => {
                TrimWorkerError::Fatal(e.to_string())
            }
            MediaError::CommandFailed(_)
            | MediaError::VideoUnreadable(_)
            | MediaError::InvalidInput(_)
            | MediaError::Timeout(_) => TrimWorkerError::ClipFailed(e.to_string()),
        }
    }
    // Only this bounded window owns running processes or staged outputs. On
    // fatal error/cancellation join every worker before their staging guards are dropped.
    struct TrimQueue<I: Iterator<Item = (PathBuf, PathBuf, f64, f64)>> {
        jobs: I,
        pending: std::collections::VecDeque<
            std::thread::JoinHandle<Result<EncodedTrim, TrimWorkerError>>,
        >,
        encoder: crate::media::TrimEncoder,
        tools: FfmpegTools,
        inputs: std::sync::Arc<Vec<PathBuf>>,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        failure: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    }
    impl<I: Iterator<Item = (PathBuf, PathBuf, f64, f64)>> TrimQueue<I> {
        fn submit(&mut self) -> Result<(), String> {
            crate::cancellation::check()?;
            let Some((source, output, start, length)) = self.jobs.next() else {
                return Ok(());
            };
            let mut encoder = self.encoder.clone();
            let tools = self.tools.clone();
            let inputs = self.inputs.clone();
            let stop = self.stop.clone();
            let failure = self.failure.clone();
            self.pending.push_back(std::thread::spawn(move || {
                let result: Result<EncodedTrim, TrimWorkerError> =
                    crate::media::with_task_stop(stop.clone(), || {
                        crate::cancellation::check().map_err(TrimWorkerError::Fatal)?;
                        let started = Instant::now();
                        let staged =
                            crate::media_output::MediaOutput::reserve(&output, false, &inputs)
                                .map_err(|e| TrimWorkerError::Fatal(e.to_string()))?;
                        let encode_started = Instant::now();
                        let encoder = encoder
                            .trim_clip(&source, staged.temporary(), start, length)
                            .map_err(classify_media_error)?
                            .to_owned();
                        let encode_seconds = encode_started.elapsed().as_secs_f64();
                        let probe_started = Instant::now();
                        tools
                            .duration_sec(staged.temporary())
                            .map_err(classify_media_error)?;
                        Ok(EncodedTrim {
                            staged,
                            encoder,
                            encode_seconds,
                            probe_seconds: probe_started.elapsed().as_secs_f64(),
                            started,
                        })
                    });
                if let Err(TrimWorkerError::Fatal(error)) = &result {
                    let mut first = failure.lock().unwrap();
                    if first.is_none() {
                        *first = Some(error.clone());
                    }
                    stop.store(true, Ordering::Release);
                }
                result
            }));
            Ok(())
        }
        fn next(&mut self) -> Result<Result<EncodedTrim, String>, String> {
            let result = self
                .pending
                .pop_front()
                .ok_or("missing trim worker")?
                .join()
                .map_err(|_| "trim worker panicked".to_owned())?;
            if let Some(error) = self.failure.lock().unwrap().as_ref() {
                return Err(error.clone());
            }
            match result {
                Ok(encoded) => Ok(Ok(encoded)),
                Err(TrimWorkerError::ClipFailed(error)) => Ok(Err(error)),
                Err(TrimWorkerError::Fatal(error)) => Err(error),
            }
        }
    }
    impl<I: Iterator<Item = (PathBuf, PathBuf, f64, f64)>> Drop for TrimQueue<I> {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            for worker in self.pending.drain(..) {
                // Result owns the staging guard, including successfully encoded
                // clips that must never be published after another task failed.
                let _ = worker.join();
            }
        }
    }
    struct ScanJob {
        source: Source,
        config: scanner::OcrConfig,
        candidates: Vec<f64>,
        cache_key: Option<String>,
    }
    struct WorkerScanOutput {
        result: ScanResult,
        codec_name: Option<String>,
        cache_hit: bool,
        cache_read_seconds: f64,
        cache_write_seconds: f64,
        cache_write_failed: bool,
    }
    fn progress(current: usize, total: usize, workers: usize) {
        let _ = write_stdout_line(&format!(
            "PROGRESS {}",
            json!({"phase":"scan","current":current,"total":total,"workers":workers})
        ));
    }
    /// Emit phase start: current=0, workers=N (N=0 means no work/phase skipped).
    fn progress_phase_start(phase: &str, total: usize, workers: usize) {
        let _ = write_stdout_line(&format!(
            "PROGRESS {}",
            json!({"phase":phase,"event":"start","current":0,"total":total,"workers":workers})
        ));
    }
    fn progress_phase_current(phase: &str, current: usize, total: usize, workers: usize) {
        let _ = write_stdout_line(&format!(
            "PROGRESS {}",
            json!({"phase":phase,"current":current,"total":total,"workers":workers})
        ));
    }
    fn progress_phase_done(phase: &str, total: usize, workers: usize) -> Result<(), String> {
        crate::cancellation::check()?;
        write_stdout_line(&format!(
            "PROGRESS {}",
            json!({"phase":phase,"event":"done","current":total,"total":total,"workers":workers})
        ))
        .map_err(|e| e.to_string())?;
        Ok(())
    }
    fn progress_phase_skipped(phase: &str, reason: &str, planned: usize) {
        let _ = write_stdout_line(&format!(
            "PROGRESS {}",
            json!({"phase":phase,"event":"skipped","current":0,"total":0,"workers":0,"reason":reason,"planned":planned})
        ));
    }
    fn available_memory_gb() -> Option<f64> {
        #[cfg(windows)]
        {
            #[repr(C)]
            struct MemoryStatus {
                length: u32,
                load: u32,
                total: u64,
                available: u64,
                total_page: u64,
                available_page: u64,
                total_virtual: u64,
                available_virtual: u64,
                extended: u64,
            }
            #[link(name = "kernel32")]
            extern "system" {
                fn GlobalMemoryStatusEx(status: *mut MemoryStatus) -> i32;
            }
            let mut m = MemoryStatus {
                length: std::mem::size_of::<MemoryStatus>() as u32,
                load: 0,
                total: 0,
                available: 0,
                total_page: 0,
                available_page: 0,
                total_virtual: 0,
                available_virtual: 0,
                extended: 0,
            };
            if unsafe { GlobalMemoryStatusEx(&mut m) } != 0 {
                Some(m.available as f64 / 1073741824.0)
            } else {
                None
            }
        }
        #[cfg(not(windows))]
        {
            None
        }
    }
    fn workers(c: &Config, count: usize) -> usize {
        if c.jobs != "auto" {
            return c.jobs.parse().unwrap();
        }
        if count < 2
            || std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
                < 8
            || available_memory_gb().is_some_and(|m| m < 12.0)
        {
            1
        } else {
            2
        }
    }
    fn is_unreadable(e: &MediaError) -> bool {
        matches!(e, MediaError::VideoUnreadable(_))
    }
    fn scan(
        job: &ScanJob,
        tools: &FfmpegTools,
        engine: &crate::OcrEngine<crate::PpOcrRecognizer>,
    ) -> Result<(ScanResult, Option<String>), String> {
        let started = Instant::now();
        let meta = match tools.probe_metadata(&job.source.path) {
            Ok(m) => m,
            Err(e) if is_unreadable(&e) => {
                return Ok((
                    ScanResult {
                        provider: None,
                        duration: 0.0,
                        source_seconds: 0.0,
                        probe_seconds: started.elapsed().as_secs_f64(),
                        detections: None,
                        error: Some(format!(
                            "ffprobe duration probe failed for {}: {e}",
                            job.source.path.display()
                        )),
                        ..ScanResult::default()
                    },
                    None,
                ))
            }
            Err(e) => return Err(e.to_string()),
        };
        let duration = meta.duration;
        let codec_name = meta.codec_name;
        let probe_seconds = started.elapsed().as_secs_f64();
        let mut backend = match scan_adapter::backend(&job.source, tools, engine) {
            Ok(b) => b,
            Err(e) if is_unreadable(&e) => {
                return Ok((
                    ScanResult {
                        provider: None,
                        duration,
                        source_seconds: 0.0,
                        probe_seconds,
                        detections: None,
                        error: Some(e.to_string()),
                        ..ScanResult::default()
                    },
                    codec_name,
                ))
            }
            Err(e) => return Err(e.to_string()),
        };
        let rules = crate::events::language_profile(job.source.language.code())?;
        match scanner::detect_events(&mut backend, &rules, duration, &job.candidates, &job.config) {
            Ok(report) => Ok((
                ScanResult {
                    provider: None,
                    duration,
                    probe_seconds,
                    source_seconds: 0.0,
                    detections: Some(scan_adapter::planning_detections(report.detections)?),
                    current_stats: Some(report.stats),
                    current_work: Some(report.work),
                    error: None,
                },
                codec_name,
            )),
            Err(e)
                if scanner::ScanBackend::failure_kind(&backend)
                    == scanner::ScanFailureKind::SourceUnreadable =>
            {
                Ok((
                    ScanResult {
                        provider: None,
                        duration,
                        source_seconds: 0.0,
                        probe_seconds,
                        detections: None,
                        error: Some(e),
                        ..ScanResult::default()
                    },
                    codec_name,
                ))
            }
            Err(e) => Err(e),
        }
    }
    fn run_id() -> String {
        static ID: AtomicUsize = AtomicUsize::new(0);
        format!(
            "{:016x}{:08x}{:08x}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos() as u64,
            std::process::id(),
            ID.fetch_add(1, Ordering::Relaxed)
        )
    }
    fn profile_line(
        c: &Config,
        index: usize,
        total: usize,
        source: &Source,
        status: &str,
        d: &Detection,
        t: Timing,
    ) {
        if !c.profile || c.quiet {
            return;
        }
        let _ = write_stdout_line(&format!("PROFILE [{index:02}/{total}] {status} target={} probe={:.3}s detect={:.3}s ocr_predict={:.3}s ocr_frame={:.3}s samples={} coarse={} refine={} gate_skipped={} ocr_requests={} ocr_successes={} ocr_cache_hits={} ocr_skipped={} termination={} trim={:.3}s total={:.3}s | {}",if d.target.is_empty(){"-"}else{&d.target},t.probe,d.detect_seconds,d.ocr_seconds,d.ocr_frame_seconds,d.sampled_count,d.ocr_coarse_frames,d.ocr_refine_frames,d.ocr_gate_skipped_frames,d.ocr_requests,d.ocr_successes,d.ocr_cache_hits,d.ocr_skipped,if d.termination_reason.is_empty(){"-"}else{&d.termination_reason},t.trim,t.total,source.path.file_name().unwrap().to_string_lossy()));
    }
    fn skip(
        c: &Config,
        index: usize,
        total: usize,
        source: &Source,
        d: &Detection,
        t: Timing,
        early: bool,
    ) {
        if c.quiet {
            return;
        }
        let name = source.path.file_name().unwrap().to_string_lossy();
        if early {
            let _ = write_stdout_line(&format!(
                "[{index:02}/{total}] SKIP {} {}s < {:.3}s {} lang={} | {name}",
                d.target,
                if d.event_secs.is_empty() {
                    format!("{:.3}", d.event_sec.unwrap_or(0.0))
                } else {
                    d.event_secs.clone()
                },
                c.min_event_sec.max(0.0),
                d.method,
                source.language.code()
            ));
        } else {
            let _ = write_stdout_line(&format!(
                "[{index:02}/{total}] SKIP {} {} lang={} | {name} | {}",
                d.target,
                d.method,
                source.language.code(),
                d.text.chars().take(80).collect::<String>()
            ));
        }
        profile_line(c, index, total, source, "SKIP", d, t)
    }
    pub fn run(c: Config) -> Result<u8, String> {
        crate::cancellation::set_phase(crate::cancellation::CancelPhase::Startup);
        crate::cancellation::check()?;
        let started = Instant::now();
        let mut phases = PhaseTimings::default();
        let run_id = run_id();
        if c.ocr_width < 0 {
            return Err("--ocr-width must be a non-negative integer".into());
        }
        let inputs = source_files::select(&c)?;
        let paths = OutputPaths::plan(&c, &inputs).map_err(|e| e.to_string())?;
        if c.dry_run && c.overwrite {
            eprintln!(
                "Notice: --overwrite (-y) is ignored in --dry-run mode; existing output directory will not be deleted or overwritten (writing dry-run reports to {}).",
                paths.directory.display()
            );
        }
        let mut tools = FfmpegTools::discover(c.ffmpeg.as_deref(), c.ffprobe.as_deref())
            .map_err(|e| e.to_string())?;
        tools.verbose = c.verbose;
        if let Some(path) = c.candidate_csv.as_deref() {
            source_files::validate_candidate_csv(path)?;
        }
        let candidates_path = source_files::discover_candidates(&c, &inputs);
        let candidates = source_files::read_candidates(candidates_path.as_deref())?;
        let mut settings = EngineSettings::from_config(&c)?;
        let jobs = workers(&c, inputs.sources.len());
        let cpu = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        settings.threads = settings
            .threads
            .min((cpu / jobs.min(inputs.sources.len())).max(1));
        let cache_dir = c.effective_cache_dir(&inputs.base_folder);
        let full_scan = match c.scan_mode {
            crate::config::ScanMode::Fast => false,
            crate::config::ScanMode::Full => true,
            crate::config::ScanMode::Auto => !candidates_path.as_ref().is_some_and(|p| p.exists()),
        };
        if c.verbose {
            for (flag, value) in [
                ("--before", c.before),
                ("--after", c.after),
                ("--min-event-sec", c.min_event_sec),
                ("--molotov-elim-before", c.molotov_elim_before),
            ] {
                if value < 0.0 {
                    eprintln!("Notice: {flag}={value} is negative and will be clamped to 0.0.");
                }
            }
            eprintln!("windows_only=true\nsources={}\ndetector=ocr\ngame_lang={}\ndetected_game_langs={}\ntarget={}\nmin_event_sec={:.3}\nmolotov_elim_before={:.3}\nffmpeg={}\noutput_dir={}\nmerge_output={}\nmerge={}\njobs={}{}\nfast_path={}\nbrightness_gate_mode={}\ncache_dir={}\nscan_mode={}\nfull_scan={}\ncandidate_csv={}",inputs.sources.len(),c.game_lang.code(),source_files::language_counts(&inputs).into_iter().map(|(k,v)|format!("{k}:{v}")).collect::<Vec<_>>().join(","),c.target.code(),c.min_event_sec.max(0.0),c.molotov_elim_before.max(0.0),tools.ffmpeg.display(),paths.directory.display(),paths.merged.display(),c.merge_enabled(inputs.single_file),jobs,if c.jobs=="auto"{" (auto)"}else{""},c.fast_path,c.effective_brightness_gate_mode().code(),cache_dir.as_ref().map(|p|p.display().to_string()).unwrap_or_default(),format!("{:?}",c.scan_mode).to_lowercase(),full_scan,candidates_path.as_ref().map(|p|p.display().to_string()).unwrap_or_default());
        }
        let ffmpeg_version = tools.version_token();
        let mut codec_counts = BTreeMap::<String, usize>::new();
        let total = inputs.sources.len();
        progress(0, total, jobs);
        phases.enter(Phase::Scan, started.elapsed().as_secs_f64());
        crate::cancellation::set_phase(crate::cancellation::CancelPhase::Scan);
        let mut cached_sources = vec![false; total];
        let mut source_scan_configs = Vec::new();
        let mut results: Vec<Option<ScanResult>> = vec![None; total];
        let mut pending_jobs = Vec::new();
        let mut cache_status = BTreeMap::new();
        let (mut cache_hits, mut cache_misses, mut cache_write_failures) = (0usize, 0usize, 0usize);
        let (mut cache_read_seconds, mut cache_write_seconds) = (0.0, 0.0);
        let mut completed = 0;
        let mut ocr_scanned_count = 0usize;
        for (index, source) in inputs.sources.iter().enumerate() {
            let config = scan_adapter::source_config(&c, source, candidates_path.as_deref());
            config.validate()?;
            source_scan_configs.push(json!({"source_index":index + 1,"force_full_scan":source.force_full_scan,"config":config}));
            let mut times = candidates
                .get(
                    &source
                        .path
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                )
                .cloned()
                .unwrap_or_default();
            times.sort_by(f64::total_cmp);
            pending_jobs.push((
                index,
                ScanJob {
                    source: source.clone(),
                    config,
                    candidates: times,
                    cache_key: None,
                },
            ));
        }
        // Compute cache keys in parallel across up to `jobs` workers when cache is enabled
        // so identical content/config sources in the same batch are only scanned once.
        if cache_dir.is_some() && !pending_jobs.is_empty() {
            let hash_workers = jobs.min(pending_jobs.len()).max(1);
            let next_hash = AtomicUsize::new(0);
            let mut computed_keys: Vec<Option<Result<String, String>>> =
                vec![None; pending_jobs.len()];
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::scope(|scope| {
                for _ in 0..hash_workers {
                    let (tx, pending_jobs, next_hash, identity) =
                        (tx.clone(), &pending_jobs, &next_hash, &settings.identity);
                    scope.spawn(move || loop {
                        if crate::cancellation::is_cancelled() {
                            break;
                        }
                        let slot = next_hash.fetch_add(1, Ordering::Relaxed);
                        let Some((_, job)) = pending_jobs.get(slot) else {
                            break;
                        };
                        let key = persistent_cache::cache_key(
                            &job.source.path,
                            &json!({"config": &job.config, "candidate_times": &job.candidates}),
                            identity,
                        )
                        .map_err(|e| e.to_string());
                        if tx.send((slot, key)).is_err() {
                            break;
                        }
                    });
                }
                drop(tx);
                for (slot, key) in rx {
                    computed_keys[slot] = Some(key);
                }
            });
            crate::cancellation::check()?;
            for (slot, key_result) in computed_keys.into_iter().enumerate() {
                if let Some(res) = key_result {
                    pending_jobs[slot].1.cache_key = Some(res?);
                }
            }
        }
        let key_entries: Vec<(usize, Option<&str>)> = pending_jobs
            .iter()
            .map(|(index, job)| (*index, job.cache_key.as_deref()))
            .collect();
        let batch_plan = plan_batch_scan_queue(&key_entries);
        let primary_set: std::collections::HashSet<usize> =
            batch_plan.primary_indices.iter().copied().collect();
        let mut shared_key_followers = batch_plan.followers_by_primary;
        let mut queue = Vec::with_capacity(batch_plan.primary_indices.len());
        for (index, job) in pending_jobs {
            if primary_set.contains(&index) {
                queue.push((index, job));
            }
        }
        // No unbounded future queue or shared mutable OCR session. At most min(jobs,
        // source_count) workers each own one reusable session per OCR language.
        let mut scan_error = None;
        let mut panicked_sources: Vec<(usize, Value)> = Vec::new();
        let profile_enabled = c.profile && !c.quiet;
        let verbose_enabled = c.verbose;
        let mode = c.ocr_provider;
        run_scan_workers(
            &queue,
            jobs,
            crate::cancellation::is_cancelled,
            HashMap::<&'static str, _>::new,
            |engines, index, job| {
                let mut read_seconds = 0.0;
                let cache_key =
                    if let (Some(dir), Some(key)) = (&cache_dir, job.cache_key.as_deref()) {
                        let read_started = Instant::now();
                        let cached = persistent_cache::read::<CachedScan>(dir, key);
                        read_seconds = read_started.elapsed().as_secs_f64();
                        if let Some(mut cached) = cached {
                            if let Some(provider) = &mut cached.provider {
                                if let Some(object) = provider.as_object_mut() {
                                    object.remove("source");
                                }
                                provider["source_index"] = json!(index + 1);
                                provider["provider_mode"] = json!(mode.code());
                                if let Some(reason) = provider["fallback_reason"].as_str() {
                                    provider["fallback_reason"] =
                                        json!(crate::provider_diagnostics::redact(
                                            reason,
                                            &settings.model_dir
                                        ));
                                }
                                provider["cache_hit"] = json!(true);
                            }
                            let detections = cached.detections;
                            let probe = Instant::now();
                            let duration = if let Some(d) = detections.first() {
                                Ok(d.duration_sec)
                            } else {
                                tools.duration_sec(&job.source.path)
                            };
                            let probe_seconds = if detections.is_empty() {
                                probe.elapsed().as_secs_f64()
                            } else {
                                0.0
                            };
                            let result = match duration {
                                Ok(duration) => ScanResult {
                                    provider: cached.provider,
                                    duration,
                                    source_seconds: 0.0,
                                    probe_seconds,
                                    detections: Some(detections),
                                    error: None,
                                    ..ScanResult::default()
                                },
                                Err(e) if is_unreadable(&e) => ScanResult {
                                    provider: cached.provider,
                                    duration: 0.0,
                                    source_seconds: 0.0,
                                    probe_seconds,
                                    detections: None,
                                    error: Some(format!(
                                        "ffprobe duration probe failed for {}: {e}",
                                        job.source.path.display()
                                    )),
                                    ..ScanResult::default()
                                },
                                Err(e) => return Err(e.to_string()),
                            };
                            let codec_name = tools.source_codec(&job.source.path);
                            return Ok(WorkerScanOutput {
                                result,
                                codec_name,
                                cache_hit: true,
                                cache_read_seconds: read_seconds,
                                cache_write_seconds: 0.0,
                                cache_write_failed: false,
                            });
                        }
                        Some(key)
                    } else {
                        None
                    };

                let source_started = Instant::now();
                let mut provider = None;
                let result: Result<(ScanResult, Option<String>), String> = (|| {
                    let lang = if job.source.language.code() == "en" {
                        "en"
                    } else {
                        "ch"
                    };
                    if !engines.contains_key(lang) {
                        let init = Instant::now();
                        let engine = settings.engine()?;
                        engines.insert(lang, engine);
                        if profile_enabled {
                            let _ = write_stdout_line(&format!(
                                "PROFILE ocr_init={:.3}s lang={lang}",
                                init.elapsed().as_secs_f64()
                            ));
                        }
                    }
                    let scan_result = scan(job, &tools, &engines[lang]);
                    let info = engines[lang].provider_info();
                    provider = Some(
                        json!({"source_index":index + 1,"provider_mode":mode.code(),"provider_requested":crate::provider_name(info.requested),"provider_actual":crate::provider_name(info.provider),"device_id":info.device_id,"model_version":settings.manifest.model_version,"fallback_reason":info.fallback_reason.as_deref().map(|reason| crate::provider_diagnostics::redact(reason, &settings.model_dir)),"cache_hit":false}),
                    );
                    let (mut result, codec_name) = scan_result?;
                    result.provider = provider.clone();
                    Ok((result, codec_name))
                })();
                let mut write_seconds = 0.0;
                let mut cache_write_failed = false;
                let result = result.map(|(mut r, codec_name)| {
                    r.source_seconds = source_started.elapsed().as_secs_f64();
                    if let (Some(dir), Some(key), Some(d)) = (&cache_dir, &cache_key, &r.detections)
                    {
                        let t = Instant::now();
                        if let Err(error) = persistent_cache::write(
                            dir,
                            key,
                            &CachedScan {
                                detections: d.clone(),
                                provider: r.provider.clone(),
                            },
                        ) {
                            cache_write_failed = true;
                            if verbose_enabled {
                                eprintln!(
                                    "WARN cache write failed for {} ({}): {}",
                                    job.source.path.display(),
                                    dir.display(),
                                    error
                                );
                            }
                        }
                        write_seconds = t.elapsed().as_secs_f64();
                    }
                    WorkerScanOutput {
                        result: r,
                        codec_name,
                        cache_hit: false,
                        cache_read_seconds: read_seconds,
                        cache_write_seconds: write_seconds,
                        cache_write_failed,
                    }
                });
                if verbose_enabled {
                    if let Err(error) = &result {
                        eprintln!(
                            "OCR mode={} requested={} actual={} device_id={} fallback={} cache_hit=false",
                            mode.code(),
                            crate::provider_name(settings.provider),
                            provider
                                .as_ref()
                                .and_then(|p| p["provider_actual"].as_str())
                                .unwrap_or("unknown"),
                            settings.device_id,
                            provider
                                .as_ref()
                                .map(|p| p["fallback_reason"].as_str().unwrap_or("").to_owned())
                                .unwrap_or_else(|| {
                                    crate::provider_diagnostics::redact(error, &settings.model_dir)
                                }),
                        );
                    }
                }
                result
            },
            |index, outcome| {
                let name = inputs.sources[index]
                    .path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                match outcome {
                    ScanWorkerOutcome::Ok(output) => {
                        let codec_label = output
                            .codec_name
                            .clone()
                            .unwrap_or_else(|| "unknown".into());
                        *codec_counts.entry(codec_label.clone()).or_default() += 1;
                        cache_read_seconds += output.cache_read_seconds;
                        cache_write_seconds += output.cache_write_seconds;
                        if output.cache_write_failed {
                            cache_write_failures += 1;
                        }
                        if output.cache_hit {
                            cache_status.insert(name, "hit".to_string());
                            cache_hits += 1;
                            cached_sources[index] = true;
                        } else {
                            if cache_dir.is_some() {
                                cache_status.insert(name, "miss".to_string());
                                cache_misses += 1;
                            } else {
                                cache_status.insert(name, "disabled".to_string());
                            }
                            ocr_scanned_count += 1;
                        }
                        if let Some(followers) = shared_key_followers.remove(&index) {
                            for follower_index in followers {
                                let follower_name = inputs.sources[follower_index]
                                    .path
                                    .file_name()
                                    .unwrap()
                                    .to_string_lossy()
                                    .into_owned();
                                *codec_counts.entry(codec_label.clone()).or_default() += 1;
                                cache_status.insert(follower_name, "hit".to_string());
                                cache_hits += 1;
                                cached_sources[follower_index] = true;
                                let mut follower_result = output.result.clone();
                                follower_result.source_seconds = 0.0;
                                follower_result.probe_seconds = 0.0;
                                follower_result.current_stats = None;
                                follower_result.current_work = None;
                                if let Some(provider) = &mut follower_result.provider {
                                    provider["source_index"] = json!(follower_index + 1);
                                    provider["cache_hit"] = json!(true);
                                }
                                results[follower_index] = Some(follower_result);
                                completed += 1;
                                progress(completed, total, jobs);
                            }
                        }
                        results[index] = Some(output.result);
                    }
                    ScanWorkerOutcome::Err(e) => {
                        if scan_error.is_none() {
                            scan_error = Some(e);
                        }
                    }
                    ScanWorkerOutcome::Panicked(error) => {
                        eprintln!(
                            "WARN scan worker panicked on source {}: {}",
                            index + 1,
                            error
                        );
                        panicked_sources.push((
                            index,
                            json!({
                                "source_index": index + 1,
                                "source": inputs.sources[index].path.display().to_string(),
                                "error": error,
                            }),
                        ));
                        if let Some(followers) = shared_key_followers.remove(&index) {
                            for follower_index in followers {
                                results[follower_index] = Some(ScanResult {
                                    detections: None,
                                    error: Some(error.clone()),
                                    ..Default::default()
                                });
                                completed += 1;
                                progress(completed, total, jobs);
                            }
                        }
                        results[index] = Some(ScanResult {
                            detections: None,
                            error: Some(error),
                            ..Default::default()
                        });
                    }
                }
                completed += 1;
                progress(completed, total, jobs);
            },
        );
        panicked_sources.sort_by_key(|(index, _)| *index);
        let panicked_sources: Vec<Value> = panicked_sources
            .into_iter()
            .map(|(_, value)| value)
            .collect();
        let active_ocr_workers = jobs.min(ocr_scanned_count);
        phases.enter(Phase::Planning, started.elapsed().as_secs_f64());
        crate::cancellation::set_phase(crate::cancellation::CancelPhase::Planning);
        let mut telemetry_current = reports::ScanTelemetry::default();
        let mut telemetry_historical = HistoricalSnapshotTelemetry::default();
        for (index, result) in results.iter().enumerate() {
            if let Some(result) = result {
                telemetry_current.probe_seconds_sum += result.probe_seconds;
                if cached_sources[index] {
                    telemetry_historical.add(result);
                } else if let (Some(stats), Some(work)) =
                    (&result.current_stats, &result.current_work)
                {
                    telemetry_current.add_current(stats, work);
                } else {
                    telemetry_current.sources += 1;
                    telemetry_current.sources_without_detection_telemetry += 1;
                }
            }
        }
        let providers = results
            .iter()
            .filter_map(|r| r.as_ref().and_then(|r| r.provider.clone()))
            .collect::<Vec<_>>();
        if c.verbose {
            for provider in &providers {
                eprintln!(
                    "OCR mode={} requested={} actual={} device_id={} fallback={} cache_hit={}",
                    c.ocr_provider.code(),
                    provider["provider_requested"].as_str().unwrap_or("unknown"),
                    provider["provider_actual"].as_str().unwrap_or("unknown"),
                    c.ocr_device_id,
                    provider["fallback_reason"].as_str().unwrap_or(""),
                    provider["cache_hit"].as_bool().unwrap_or(false),
                );
            }
        }
        if let Some(error) = scan_error {
            return Err(error);
        }
        crate::cancellation::check()?;
        // Never destroy old output merely because a model or scanning backend failed.
        let backup_dir = paths.prepare(&c, &inputs).map_err(|e| e.to_string())?;
        let mut records = Vec::<Record>::new();
        let mut clips = Vec::new();
        let mut targets: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
        let mut archived = Vec::new();
        let mut encoders = BTreeMap::<String, usize>::new();
        let mut trim_tasks = Vec::new();
        let (mut encode_sum, mut output_probe_sum, mut publication_sum, mut task_total_sum) =
            (0.0, 0.0, 0.0, 0.0);
        let mut dedupe_work = Value::Null;
        let mut trim_workers: usize = 0;
        let mut trim_encoder =
            crate::media::TrimEncoder::new(&tools).with_preserve_hdr(c.preserve_hdr);
        let mut merge_outputs = Vec::new();
        let (mut merge_duration, mut merge_size) = (0.0, 0.0);
        let (mut originals_dir, mut originals_moved, mut originals_failed) = (String::new(), 0, 0);
        let run_result: Result<(), String> = (|| {
            let input_files = inputs
                .sources
                .iter()
                .map(|s| s.path.clone())
                .collect::<Vec<_>>();
            // Prepare every source before emitting any trim: a later recording may
            // contain more of the requested context. Keep per-source planning order.
            let configs = inputs
                .sources
                .iter()
                .map(|source| PlanningConfig {
                    seconds_before: c.before,
                    seconds_after: c.after,
                    min_event_sec: Some(c.min_event_sec),
                    molotov_elim_before: Some(c.molotov_elim_before),
                    game_lang: source.language.code().into(),
                    split_targets: c.split_targets(),
                })
                .collect::<Vec<_>>();
            let mut early_skips = Vec::new();
            let mut prepared = Vec::new();
            for (index, source) in inputs.sources.iter().enumerate() {
                let result = results[index]
                    .as_mut()
                    .ok_or("worker did not return a scan result")?;
                let (kept, skipped) = match result.detections.as_ref() {
                    Some(d) if !(d.len() == 1 && d[0].event_sec.is_none()) => {
                        planning::prepare_detections(d.clone(), &configs[index])
                    }
                    _ => (Vec::new(), Vec::new()),
                };
                prepared.push((source.path.clone(), kept));
                early_skips.push(skipped);
            }
            phases.enter(Phase::Dedupe, started.elapsed().as_secs_f64());
            crate::cancellation::set_phase(crate::cancellation::CancelPhase::Dedupe);
            let dedupe_candidates: usize = prepared
                .iter()
                .flat_map(|(_, ds)| ds.iter())
                .filter(|d| d.event_sec.is_some() && !d.event_key.is_empty())
                .count();
            let dedupe_workers = if dedupe_candidates > 0 { 1 } else { 0 };
            progress_phase_start("dedupe", dedupe_candidates, dedupe_workers);
            let (duplicates, work) = crate::dedupe::cross_source_duplicates_profiled(
                &prepared,
                &mut |path| {
                    crate::media::FfmpegFrameSource::open(path, &tools, None)
                        .map(|source| {
                            Box::new(source) as Box<dyn crate::dedupe::VerificationFrames>
                        })
                        .map_err(|e| e.to_string())
                },
                Some(&|current: usize, total: usize| {
                    // Guard: do not emit false done after cancellation.
                    if !crate::cancellation::is_cancelled() {
                        progress_phase_current("dedupe", current, total, dedupe_workers);
                    }
                }),
            );
            dedupe_work = json!(work);
            progress_phase_done("dedupe", dedupe_candidates, dedupe_workers)?;
            phases.enter(Phase::Planning, started.elapsed().as_secs_f64());
            crate::cancellation::set_phase(crate::cancellation::CancelPhase::Planning);
            // Final grouping, sequence numbers and destinations are fixed for the
            // whole run before any encoding. Keep source and per-source plan order.
            let mut duplicate_skips = vec![Vec::new(); total];
            let mut planned = Vec::new();
            let mut sequence = 0;
            for (source_index, source) in inputs.sources.iter().enumerate() {
                crate::cancellation::check()?;
                let mut retained = Vec::new();
                for (position, mut d) in std::mem::take(&mut prepared[source_index].1)
                    .into_iter()
                    .enumerate()
                {
                    if duplicates.contains(&(source_index, position)) {
                        d.method = "skipped-cross-source-duplicate".into();
                        duplicate_skips[source_index].push(d);
                    } else {
                        retained.push(d);
                    }
                }
                let mut tasks = Vec::new();
                for clip in planning::plan_prepared(retained, &configs[source_index]) {
                    sequence += 1;
                    let d = &clip.detection;
                    let output = if c.dry_run {
                        None
                    } else {
                        let suffix = if matches!(d.event_count.as_str(), "" | "0" | "1") {
                            String::new()
                        } else {
                            format!("x{}", d.event_count)
                        };
                        let target = if d.target.is_empty() {
                            "event"
                        } else {
                            &d.target
                        };
                        let name = source.path.file_name().unwrap().to_string_lossy();
                        Some(
                            crate::output_files::unique_path(
                                &paths
                                    .directory
                                    .join("clips")
                                    .join(format!("{sequence:03}_{target}{suffix}_{name}")),
                            )
                            .map_err(|e| e.to_string())?,
                        )
                    };
                    tasks.push(PlannedTrim {
                        sequence,
                        clip,
                        output,
                    });
                }
                planned.push(tasks);
            }
            phases.enter(Phase::Trim, started.elapsed().as_secs_f64());
            crate::cancellation::set_phase(crate::cancellation::CancelPhase::Trim);
            let trim_total_clips: usize = planned.iter().map(|tasks| tasks.len()).sum();
            trim_workers = if trim_total_clips > 0 && !c.dry_run {
                if c.trim_jobs == "2" {
                    2.min(trim_total_clips)
                } else {
                    1
                }
            } else {
                0
            };
            if c.dry_run {
                progress_phase_skipped("trim", "dry-run", trim_total_clips);
            } else {
                progress_phase_start("trim", trim_total_clips, trim_workers);
            }
            let mut trim_completed_clips: usize = 0;
            if trim_workers > 0 {
                trim_encoder
                    .ensure_capability()
                    .map_err(|e| e.to_string())?;
            }
            let trim_jobs = planned
                .iter()
                .zip(&inputs.sources)
                .flat_map(|(tasks, source)| {
                    tasks.iter().filter_map(move |task| {
                        task.output.as_ref().map(|output| {
                            (
                                source.path.clone(),
                                output.clone(),
                                task.clip.start_sec,
                                task.clip.end_sec - task.clip.start_sec,
                            )
                        })
                    })
                });
            let mut trim_queue = TrimQueue {
                jobs: trim_jobs,
                pending: Default::default(),
                encoder: trim_encoder.clone(),
                tools: tools.clone(),
                inputs: std::sync::Arc::new(input_files.clone()),
                stop: Default::default(),
                failure: Default::default(),
            };
            for _ in 0..trim_workers {
                trim_queue.submit()?;
            }
            // Workers may finish out of order; publication and all downstream
            // consumers follow the already fixed planning sequence.
            for (index, source) in inputs.sources.iter().enumerate() {
                crate::cancellation::check()?;
                let index = index + 1;
                let result = results[index - 1]
                    .take()
                    .ok_or("worker did not return a scan result")?;
                let source_started = Instant::now();
                let scan_cost = if jobs == 1 {
                    result.source_seconds
                } else {
                    0.0
                };
                let name = source.path.file_name().unwrap().to_string_lossy();
                if !c.quiet && source.force_full_scan && !full_scan {
                    write_stdout_line(&format!(
                        "[{index:02}/{total}] full_scan=true multi-kill-source | {name}"
                    ))
                    .map_err(|e| e.to_string())?;
                }
                let Some(detections) = result.detections else {
                    let reason = result
                        .error
                        .unwrap_or_default()
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ");
                    if !c.quiet {
                        write_stdout_line(&format!(
                            "[{index:02}/{total}] SKIP {} video-unreadable lang={} | {name}{}",
                            c.target.code(),
                            source.language.code(),
                            if c.verbose && !reason.is_empty() {
                                format!(" | {reason}")
                            } else {
                                String::new()
                            }
                        ))
                        .map_err(|e| e.to_string())?;
                    }
                    let mut row = reports::blank_record(
                        index,
                        &source.path,
                        result.duration,
                        "unreadable",
                        "video-unreadable",
                        "ocr",
                    );
                    row.insert(
                        "ProbeSeconds".into(),
                        format!("{:.3}", result.probe_seconds),
                    );
                    row.insert(
                        "TotalSeconds".into(),
                        format!("{:.3}", scan_cost + source_started.elapsed().as_secs_f64()),
                    );
                    records.push(row);
                    continue;
                };
                if detections.len() == 1 && detections[0].event_sec.is_none() {
                    let d = &detections[0];
                    let timing = Timing {
                        probe: result.probe_seconds,
                        trim: 0.0,
                        total: scan_cost + source_started.elapsed().as_secs_f64(),
                    };
                    skip(&c, index, total, source, d, timing, false);
                    records.push(reports::skipped_record(index, &source.path, d, timing));
                    continue;
                }
                for d in std::mem::take(&mut early_skips[index - 1]) {
                    let timing = Timing {
                        probe: result.probe_seconds,
                        trim: 0.0,
                        total: scan_cost + source_started.elapsed().as_secs_f64(),
                    };
                    skip(&c, index, total, source, &d, timing, true);
                    records.push(reports::skipped_record(index, &source.path, &d, timing));
                }
                for d in std::mem::take(&mut duplicate_skips[index - 1]) {
                    let timing = Timing {
                        probe: result.probe_seconds,
                        trim: 0.0,
                        total: scan_cost + source_started.elapsed().as_secs_f64(),
                    };
                    skip(&c, index, total, source, &d, timing, false);
                    records.push(reports::skipped_record(index, &source.path, &d, timing));
                }
                let mut produced = false;
                let mut source_failed = false;
                for task in &planned[index - 1] {
                    crate::cancellation::check()?;
                    let plan = &task.clip;
                    let d = &plan.detection;
                    let mut encoder = String::new();
                    let mut output = String::new();
                    let mut trim_seconds = 0.0;
                    if let Some(path) = &task.output {
                        let encoded = match trim_queue.next()? {
                            Ok(encoded) => encoded,
                            Err(reason) => {
                                crate::cancellation::check()?;
                                trim_queue.submit()?;
                                source_failed = true;
                                eprintln!(
                                    "[{index:02}/{total}] TRIM-FAILED {} {:.3}-{:.3} | {name} | {reason}",
                                    d.target, plan.start_sec, plan.end_sec,
                                );
                                let t = Timing {
                                    probe: result.probe_seconds,
                                    trim: 0.0,
                                    total: scan_cost + source_started.elapsed().as_secs_f64(),
                                };
                                let mut row = reports::included_record(
                                    index,
                                    &source.path,
                                    d,
                                    [plan.start_sec, plan.end_sec],
                                    "",
                                    "",
                                    t,
                                );
                                row.insert("Status".into(), "trim-failed".into());
                                records.push(row);
                                continue;
                            }
                        };
                        crate::cancellation::check()?;
                        encoder = encoded.encoder;
                        trim_encoder.record_parallel_codec(&encoder);
                        trim_seconds = encoded.encode_seconds;
                        let output_probe_seconds = encoded.probe_seconds;
                        let task_started = encoded.started;
                        let staged = encoded.staged;
                        let publication_started = Instant::now();
                        staged
                            .publish(&input_files, false)
                            .map_err(|e| e.to_string())?;
                        let publication_seconds = publication_started.elapsed().as_secs_f64();
                        let total_seconds = task_started.elapsed().as_secs_f64();
                        encode_sum += trim_seconds;
                        output_probe_sum += output_probe_seconds;
                        publication_sum += publication_seconds;
                        task_total_sum += total_seconds;
                        trim_tasks.push(json!({"sequence":task.sequence,
                        "encode_seconds":reports::round3(trim_seconds),
                        "output_probe_seconds":reports::round3(output_probe_seconds),
                        "publication_seconds":reports::round3(publication_seconds),
                        "total_seconds":reports::round3(total_seconds)}));
                        *encoders.entry(encoder.clone()).or_default() += 1;
                        clips.push(path.clone());
                        if c.split_targets() {
                            targets
                                .entry(d.target.clone())
                                .or_default()
                                .push(path.clone())
                        }
                        output = path.display().to_string();
                        produced = true;
                        // Only count clips that were successfully published (not dry-run).
                        trim_completed_clips += 1;
                        progress_phase_current(
                            "trim",
                            trim_completed_clips,
                            trim_total_clips,
                            trim_workers,
                        );
                        trim_queue.submit()?;
                    }
                    let t = Timing {
                        probe: result.probe_seconds,
                        trim: trim_seconds,
                        total: scan_cost + source_started.elapsed().as_secs_f64(),
                    };
                    if !c.quiet {
                        write_stdout_line(&format!(
                            "[{index:02}/{total}] INCLUDE {} {}s {:.3}-{:.3} {} lang={} | {name}",
                            d.target,
                            if d.event_secs.is_empty() {
                                format!("{:.3}", d.event_sec.unwrap_or(0.0))
                            } else {
                                d.event_secs.clone()
                            },
                            plan.start_sec,
                            plan.end_sec,
                            d.method,
                            source.language.code()
                        ))
                        .map_err(|e| e.to_string())?;
                    }
                    profile_line(&c, index, total, source, "INCLUDE", d, t);
                    records.push(reports::included_record(
                        index,
                        &source.path,
                        d,
                        [plan.start_sec, plan.end_sec],
                        &encoder,
                        &output,
                        t,
                    ));
                }
                if produced && !source_failed {
                    archived.push(source.path.clone())
                }
            }
            if !c.dry_run {
                progress_phase_done("trim", trim_completed_clips, trim_workers)?;
            }
            // Keep the historical CSV failure gate before merge/archive, but charge
            // this reporting interval only to reporting, not to trim or merge.
            phases.enter(Phase::Reporting, started.elapsed().as_secs_f64());
            crate::cancellation::set_phase(crate::cancellation::CancelPhase::Reporting);
            reports::write_records(&paths.directory, &run_id, &records, &cache_status)
                .map_err(|e| e.to_string())?;
            phases.enter(Phase::Merge, started.elapsed().as_secs_f64());
            crate::cancellation::set_phase(crate::cancellation::CancelPhase::Merge);
            if c.merge_enabled(inputs.single_file) {
                // Build the actual output list only when there are clips and not a dry-run.
                let outputs: Vec<_> = if !clips.is_empty() && !c.dry_run {
                    if c.split_targets() {
                        ["self-death", "own-kill"]
                            .into_iter()
                            .filter_map(|target| {
                                targets.get(target).map(|clips| {
                                    (
                                        target,
                                        clips,
                                        paths
                                            .split_merges
                                            .iter()
                                            .find(|(t, _)| t == target)
                                            .unwrap()
                                            .1
                                            .clone(),
                                    )
                                })
                            })
                            .collect()
                    } else {
                        vec![(c.target.code(), &clips, paths.merged.clone())]
                    }
                } else {
                    vec![]
                };
                let merge_total = outputs.len();
                let merge_workers = if merge_total > 0 { 1 } else { 0 };
                if merge_total == 0 {
                    progress_phase_skipped(
                        "merge",
                        if c.dry_run { "dry-run" } else { "no-clips" },
                        0,
                    );
                } else {
                    progress_phase_start("merge", merge_total, merge_workers);
                }
                let mut merge_done = 0;
                for (target, clips, destination) in outputs {
                    crate::cancellation::check()?;
                    let staged = crate::media_output::MediaOutput::reserve(
                        &destination,
                        c.overwrite,
                        &input_files,
                    )
                    .map_err(|e| e.to_string())?;
                    tools
                        .concat_clips(clips, staged.temporary())
                        .map_err(|e| e.to_string())?;
                    let duration = tools
                        .duration_sec(staged.temporary())
                        .map_err(|e| e.to_string())?;
                    let size = fs::metadata(staged.temporary())
                        .map_err(|e| e.to_string())?
                        .len() as f64
                        / 1048576.0;
                    let list = staged
                        .publish(&input_files, true)
                        .map_err(|e| e.to_string())?
                        .ok_or("merge concat list was not published")?;
                    merge_duration += duration;
                    merge_size += size;
                    merge_outputs
                        .push(json!({"target":target,"path":destination,"concat_list":list}));
                    merge_done += 1;
                    progress_phase_current("merge", merge_done, merge_total, merge_workers);
                }
                if merge_total > 0 {
                    progress_phase_done("merge", merge_done, merge_workers)?;
                }
            } else {
                progress_phase_skipped("merge", "disabled", 0);
            }
            phases.enter(Phase::Archive, started.elapsed().as_secs_f64());
            crate::cancellation::set_phase(crate::cancellation::CancelPhase::Archive);
            if c.move_originals && !c.dry_run {
                crate::cancellation::check()?;
                let (dir, moved, failed) =
                    crate::output_files::archive_sources(&archived, &paths.directory)
                        .map_err(|e| e.to_string())?;
                originals_dir = dir.display().to_string();
                originals_moved = moved;
                originals_failed = failed;
            }
            Ok(())
        })();
        phases.enter(Phase::Reporting, started.elapsed().as_secs_f64());
        crate::cancellation::set_phase(crate::cancellation::CancelPhase::Reporting);
        let included = records.iter().filter(|r| r["Status"] == "included").count();
        let trim_failed = records
            .iter()
            .filter(|r| r["Status"] == "trim-failed")
            .count();
        let skipped = records
            .iter()
            .filter(|r| r["Status"] == "skipped" || r["Status"] == "unreadable")
            .count();
        let unreadable = records
            .iter()
            .filter(|r| r["Status"] == "unreadable")
            .count();
        // Reporting is frozen below after ordinary report preparation.
        let candidate_output = paths.directory.join("candidate_events.csv");
        let profile_path = paths.directory.join("profile.json");
        let csv_path = paths.directory.join("检测与裁剪记录.csv");
        let mut termination = reports::counts(&records, "TerminationReason");
        termination.remove("");
        let mut profile = json!({
            "schema_version":"2", "run_id":run_id,
            "timing_boundary":"before_final_timing_serialization_and_emission",
            "aggregates":{"cache_read_seconds_sum":reports::round3(cache_read_seconds),"cache_write_seconds_sum":reports::round3(cache_write_seconds),"trim_encode_seconds_sum":reports::round3(encode_sum),"trim_output_probe_seconds_sum":reports::round3(output_probe_sum),"trim_publication_seconds_sum":reports::round3(publication_sum),"trim_task_total_seconds_sum":reports::round3(task_total_sum)},
            "telemetry":{"current":telemetry_current,"cached_historical":telemetry_historical,"current_basis":"completed_scan_report","cached_historical_basis":"maximum_detection_snapshot_through_last_accepted_event_not_completed_scan"},
            "trim_tasks":trim_tasks,
            "dedupe_work":dedupe_work,
            "counts":{"sources":total,"duplicate_inputs_removed":inputs.duplicate_inputs_removed,"candidates":records.iter().filter(|r|!r["EventSec"].is_empty()).count(),"outputs":clips.len(),"trim_failed":trim_failed},
            "runtime":{"ocr_worker_capacity":jobs.min(total),"ocr_workers_active":active_ocr_workers,"trim_workers":trim_workers,"trim_jobs_requested":c.trim_jobs,"trim_encoder":trim_encoder.diagnostics(),"trim_validation":"ffprobe_duration_strict","ocr_provider_mode":c.ocr_provider.code(),"ocr_threads_per_worker":settings.threads,"source_codec_counts":codec_counts,"ffmpeg_version":ffmpeg_version,"scan_mode":format!("{:?}",c.scan_mode).to_lowercase(),"full_scan":full_scan,"candidate_input_present":candidates_path.is_some(),"brightness_gate_mode":c.effective_brightness_gate_mode().code(),"validation":"strict","dry_run":c.dry_run,"source_scan_configs":source_scan_configs},
            "cache":{"enabled":cache_dir.is_some(),"directory":cache_dir.as_ref().map(|p|p.display().to_string()).unwrap_or_default(),"hits":cache_hits,"misses":cache_misses,"write_failures":cache_write_failures,"hit_rate":if cache_hits+cache_misses==0{0.0}else{reports::round3(cache_hits as f64/(cache_hits+cache_misses)as f64)}},
            "candidate_csv":candidate_output,"termination_reasons":termination,"ocr_providers":providers,
            "ocr_providers_current":providers.iter().filter(|p|p["cache_hit"] != true).collect::<Vec<_>>(),
            "ocr_providers_cached_historical":providers.iter().filter(|p|p["cache_hit"] == true).collect::<Vec<_>>(),
            "scan_panic_count":panicked_sources.len(),
            "scan_panics":panicked_sources
        });
        let mut summary = json!({"source_count":total,"included_count":included,"skipped_count":skipped,"unreadable_count":unreadable,"scan_panic_count":panicked_sources.len(),"scan_panics":panicked_sources,"dry_run":c.dry_run,"detector":"ocr","game_lang":c.game_lang.code(),"detected_game_langs":source_files::language_counts(&inputs),"min_event_sec":c.min_event_sec.max(0.0),"molotov_elim_before":c.molotov_elim_before.max(0.0),"ocr_unavailable_reason":"","output_dir":paths.directory,"merge":c.merge_enabled(inputs.single_file),"split_merge_by_target":c.split_targets(),"merge_outputs":merge_outputs,"merge_output":merge_outputs.first().and_then(|m|m.get("path")).cloned().unwrap_or(json!("")),"scan_mode":format!("{:?}",c.scan_mode).to_lowercase(),"full_scan":full_scan,"candidate_csv":candidates_path.as_ref().map(|p|p.display().to_string()).unwrap_or_default(),"candidate_csv_requested":c.candidate_csv.as_ref().map(|p|p.display().to_string()).unwrap_or_default(),"candidate_csv_used":candidates_path.as_ref().map(|p|p.display().to_string()).unwrap_or_default(),"candidate_events_csv":candidate_output,"profile":profile_path,"run_id":run_id,"cache_enabled":cache_dir.is_some(),"cache_hits":cache_hits,"cache_misses":cache_misses,"cache_write_failures":cache_write_failures,"concat_list":merge_outputs.first().and_then(|m|m.get("concat_list")).cloned().unwrap_or(json!("")),"originals_dir":originals_dir,"originals_moved":originals_moved,"originals_failed":originals_failed,"csv":csv_path,"merge_duration_sec":reports::round3(merge_duration),"merge_size_mb":(merge_size*10.0).round_ties_even()/10.0,"methods":reports::counts(&records,"Method"),"detectors":reports::counts(&records,"Detector"),"encoders":encoders,"profile_total_sec":0.0});
        summary["duplicate_inputs_removed"] = json!(inputs.duplicate_inputs_removed);
        summary["trim_failed_count"] = json!(trim_failed);
        summary["ocr_providers"] = json!(providers);
        // Freeze once, after report preparation and CSV writes. Final timing
        // JSON serialization, writes and stdout emission are excluded by contract.
        profile["stages"] = phases.finish(started.elapsed().as_secs_f64());
        summary["profile_total_sec"] = profile["stages"]["total"].clone();
        if let Err(err) = run_result {
            profile["partial"] = json!(true);
            profile["failure_reason"] = json!(err);
            summary["partial"] = json!(true);
            summary["failure_reason"] = json!(err);
            if let Err(e) =
                reports::write_records(&paths.directory, &run_id, &records, &cache_status)
            {
                eprintln!("WARNING: failed to write partial CSV reports: {e}");
            }
            if let Err(e) = reports::write_json(&profile_path, &profile) {
                eprintln!("WARNING: failed to write partial profile.json: {e}");
            }
            match reports::encode_summary(
                &summary,
                c.min_event_sec.max(0.0),
                c.molotov_elim_before.max(0.0),
            )
            .and_then(|text| reports::write_text(&paths.directory.join("summary.json"), &text))
            {
                Ok(()) => {}
                Err(e) => eprintln!("WARNING: failed to write partial summary.json: {e}"),
            }
            if let Some(backup) = &backup_dir {
                eprintln!(
                    "Previous output directory preserved at: {}",
                    backup.display()
                );
            }
            return Err(err);
        }
        if trim_failed > 0 {
            let reason = format!("{trim_failed} clip(s) failed to trim");
            profile["partial"] = json!(true);
            profile["failure_reason"] = json!(&reason);
            summary["partial"] = json!(true);
            summary["failure_reason"] = json!(&reason);
        }
        reports::write_json(&profile_path, &profile).map_err(|e| e.to_string())?;
        if c.profile && !c.quiet {
            write_stdout_line(&format!(
                "PROFILE {}",
                json!({"run_id":run_id,"stages":profile["stages"]})
            ))
            .map_err(|e| e.to_string())?;
        }
        let summary_text = reports::encode_summary(
            &summary,
            c.min_event_sec.max(0.0),
            c.molotov_elim_before.max(0.0),
        )
        .map_err(|e| e.to_string())?;
        reports::write_text(&paths.directory.join("summary.json"), &summary_text)
            .map_err(|e| e.to_string())?;
        write_stdout_line(&format!("SUMMARY {summary_text}")).map_err(|e| e.to_string())?;
        if let Some(backup) = &backup_dir {
            if trim_failed > 0 {
                eprintln!(
                    "Previous output directory preserved at: {}",
                    backup.display()
                );
            } else if let Err(e) = fs::remove_dir_all(backup) {
                eprintln!(
                    "WARNING: failed to remove previous output backup {}: {e}",
                    backup.display()
                );
            }
        }
        Ok(if trim_failed > 0 {
            EXIT_RUNTIME_ERROR
        } else {
            classify_exit_code(total, included, unreadable)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn classify_exit_code_distinguishes_success_no_match_and_all_unreadable() {
        assert_eq!(classify_exit_code(2, 1, 0), EXIT_SUCCESS);
        assert_eq!(classify_exit_code(2, 1, 1), EXIT_SUCCESS);
        assert_eq!(classify_exit_code(2, 0, 0), EXIT_NO_MATCH);
        assert_eq!(classify_exit_code(2, 0, 1), EXIT_NO_MATCH);
        assert_eq!(classify_exit_code(0, 0, 0), EXIT_NO_MATCH);
        assert_eq!(classify_exit_code(2, 0, 2), EXIT_ALL_UNREADABLE);
        assert_eq!(classify_exit_code(1, 0, 1), EXIT_ALL_UNREADABLE);
    }

    #[test]
    fn format_panic_payload_handles_str_string_and_other() {
        let s: Box<dyn std::any::Any + Send> = Box::new("onnxruntime boom");
        assert_eq!(format_panic_payload(s.as_ref()), "onnxruntime boom");

        let owned: Box<dyn std::any::Any + Send> = Box::new(String::from("owned panic"));
        assert_eq!(format_panic_payload(owned.as_ref()), "owned panic");

        let other: Box<dyn std::any::Any + Send> = Box::new(42usize);
        assert_eq!(
            format_panic_payload(other.as_ref()),
            "unknown panic payload"
        );
    }

    #[test]
    fn panicking_scan_job_does_not_abort_remaining_sources() {
        let queue = vec![
            (0usize, "ok-0"),
            (1usize, "panic-str"),
            (2usize, "ok-2"),
            (3usize, "panic-string"),
            (4usize, "ok-4"),
        ];
        let mut outcomes = BTreeMap::new();
        run_scan_workers(
            &queue,
            2,
            || false,
            || 0usize,
            |state, _index, job| {
                *state += 1;
                match *job {
                    "panic-str" => panic!("simulated ppocr crash"),
                    "panic-string" => panic!("simulated crash on {}", job),
                    other => Ok(format!("done:{other}")),
                }
            },
            |index, outcome| {
                outcomes.insert(index, outcome);
            },
        );

        assert_eq!(outcomes.len(), 5);
        assert_eq!(outcomes[&0], ScanWorkerOutcome::Ok("done:ok-0".into()));
        assert_eq!(outcomes[&2], ScanWorkerOutcome::Ok("done:ok-2".into()));
        assert_eq!(outcomes[&4], ScanWorkerOutcome::Ok("done:ok-4".into()));
        assert_eq!(
            outcomes[&1],
            ScanWorkerOutcome::Panicked("scan worker panicked: simulated ppocr crash".into())
        );
        assert_eq!(
            outcomes[&3],
            ScanWorkerOutcome::Panicked(
                "scan worker panicked: simulated crash on panic-string".into()
            )
        );
    }

    #[test]
    fn write_line_to_handles_success_broken_pipe_and_other_errors() {
        struct FailingWriter(std::io::ErrorKind);
        impl std::io::Write for FailingWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(self.0, "simulated write error"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let mut buf = Vec::new();
        assert!(write_line_to(&mut buf, "SUMMARY {}").unwrap());
        assert_eq!(String::from_utf8(buf).unwrap(), "SUMMARY {}\n");

        let mut broken = FailingWriter(std::io::ErrorKind::BrokenPipe);
        assert!(!write_line_to(&mut broken, "PROGRESS {}").unwrap());

        let mut other = FailingWriter(std::io::ErrorKind::PermissionDenied);
        let err = write_line_to(&mut other, "PROGRESS {}").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn panicking_worker_init_is_caught_and_recorded() {
        let queue = vec![(0usize, "src-0"), (1usize, "src-1")];
        let mut outcomes = BTreeMap::new();
        run_scan_workers(
            &queue,
            1,
            || false,
            || -> usize { panic!("engine init exploded") },
            |_state, _index, job| Ok(job.to_string()),
            |index, outcome| {
                outcomes.insert(index, outcome);
            },
        );

        assert_eq!(outcomes.len(), 2);
        for index in [0, 1] {
            assert_eq!(
                outcomes[&index],
                ScanWorkerOutcome::Panicked("scan worker panicked: engine init exploded".into())
            );
        }
    }
}
