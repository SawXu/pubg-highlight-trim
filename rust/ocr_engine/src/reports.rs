//! Stable UTF-8 JSON and UTF-8-BOM/CRLF CSV application report contract.
use crate::planning::Detection;
use std::{
    collections::BTreeMap,
    io::{self, Write},
    path::Path,
};
/// Current-run completed scanner work, never reconstructed from event snapshots.
#[derive(Default, serde::Serialize)]
pub struct ScanTelemetry {
    pub sources: usize,
    pub sources_without_detection_telemetry: usize,
    pub probe_seconds_sum: f64,
    pub detect_seconds_sum: f64,
    pub ocr_predict_seconds_sum: f64,
    pub ocr_frame_seconds_sum: f64,
    pub refine_ocr_seconds_sum: f64,
    pub assist_ocr_seconds_sum: f64,
    pub ocr_requests: u64,
    pub ocr_successes: u64,
    pub ocr_skipped: u64,
    pub ocr_cache_hits: u64,
    pub refine_calls: u64,
    pub assist_calls: u64,
}
impl ScanTelemetry {
    pub fn add_current(
        &mut self,
        stats: &crate::scanner::OcrRuntimeStats,
        work: &crate::scanner::ScanWork,
    ) {
        self.sources += 1;
        self.detect_seconds_sum += work.detect_seconds;
        self.ocr_predict_seconds_sum += work.ocr_seconds;
        self.ocr_frame_seconds_sum += work.frame_seconds;
        self.refine_ocr_seconds_sum += stats.refine_ocr_seconds;
        self.assist_ocr_seconds_sum += stats.assist_ocr_seconds;
        self.ocr_requests += stats.ocr_requests as u64;
        self.ocr_successes += stats.ocr_successes as u64;
        self.ocr_skipped += stats.ocr_skipped as u64;
        self.ocr_cache_hits += stats.ocr_cache_hits as u64;
        self.refine_calls += stats.refine_calls as u64;
        self.assist_calls += stats.assist_calls as u64;
    }
}

/// Sequential wall-clock phases. Planning may resume after dedupe.
#[derive(Clone, Copy, Default)]
pub enum Phase {
    #[default]
    Setup,
    Scan,
    Dedupe,
    Planning,
    Trim,
    Merge,
    Archive,
    Reporting,
}
/// The caller supplies monotonic elapsed seconds, permitting controlled-clock tests.
#[derive(Default)]
pub struct PhaseTimings {
    active: Phase,
    boundary: f64,
    seconds: [f64; 8],
}
impl PhaseTimings {
    pub fn enter(&mut self, next: Phase, elapsed: f64) {
        assert!(elapsed >= self.boundary);
        self.seconds[self.active as usize] += elapsed - self.boundary;
        self.boundary = elapsed;
        self.active = next;
    }
    /// Freeze before final timing serialization: that serialization and emission
    /// are deliberately outside the measured run, avoiding recursive timing.
    pub fn finish(mut self, elapsed: f64) -> serde_json::Value {
        self.enter(Phase::Reporting, elapsed);
        let mut stages = serde_json::Map::new();
        for (name, seconds) in [
            "setup",
            "scan",
            "dedupe",
            "planning",
            "trim",
            "merge",
            "archive",
            "reporting",
        ]
        .into_iter()
        .zip(self.seconds)
        {
            stages.insert(name.into(), serde_json::json!(round3(seconds)));
        }
        stages.insert("total".into(), serde_json::json!(round3(elapsed)));
        stages.into()
    }
}
pub const RECORD_COLUMNS: &[&str] = &[
    "Index",
    "Name",
    "Target",
    "DurationSec",
    "Status",
    "EventSec",
    "EventSecs",
    "EventCount",
    "EventKeys",
    "EventWeapon",
    "ContextRule",
    "BeforeSec",
    "AfterSec",
    "KeepStartSec",
    "KeepEndSec",
    "KeepDurationSec",
    "Method",
    "Detector",
    "PaddleText",
    "PaddleScores",
    "OcrSeconds",
    "SampledFrames",
    "DetectSeconds",
    "OcrFrameSeconds",
    "OcrCoarseFrames",
    "OcrRefineFrames",
    "OcrGateSkippedFrames",
    "OcrGateReason",
    "OcrRequests",
    "OcrSuccesses",
    "OcrCacheHits",
    "OcrSkipped",
    "RefineBudgetUsed",
    "AssistBudgetUsed",
    "TerminationReason",
    "RefineOcrSeconds",
    "AssistOcrSeconds",
    "ProbeSeconds",
    "TrimSeconds",
    "TotalSeconds",
    "Encoder",
    "Output",
];
pub const CANDIDATE_COLUMNS: &[&str] = &[
    "SchemaVersion",
    "RunId",
    "Name",
    "Status",
    "Target",
    "StartSec",
    "EndSec",
    "EventSec",
    "EventSecs",
    "Score",
    "GateStatus",
    "GateReason",
    "SamplingDensity",
    "SampledFrames",
    "OcrRequests",
    "OcrSuccesses",
    "OcrSkipped",
    "OcrCacheHits",
    "OcrCoarseFrames",
    "OcrRefineFrames",
    "RefineBudgetUsed",
    "AssistBudgetUsed",
    "RefineOcrSeconds",
    "AssistOcrSeconds",
    "CacheStatus",
    "TerminationReason",
    "Method",
    "Detector",
];
pub type Record = BTreeMap<String, String>;
fn put(row: &mut Record, k: &str, v: impl ToString) {
    row.insert(k.into(), v.to_string());
}
fn fixed(n: f64) -> String {
    format!("{n:.3}")
}
fn event(n: Option<f64>) -> String {
    n.map(fixed).unwrap_or_default()
}
pub fn blank_record(
    index: usize,
    path: &Path,
    duration: f64,
    status: &str,
    method: &str,
    detector: &str,
) -> Record {
    let mut r = RECORD_COLUMNS
        .iter()
        .map(|k| (k.to_string(), String::new()))
        .collect::<Record>();
    for (k, v) in [
        ("Index", index.to_string()),
        (
            "Name",
            path.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
        ),
        ("DurationSec", fixed(duration)),
        ("Status", status.into()),
        ("Method", method.into()),
        ("Detector", detector.into()),
    ] {
        put(&mut r, k, v)
    }
    for k in [
        "OcrSeconds",
        "DetectSeconds",
        "OcrFrameSeconds",
        "RefineOcrSeconds",
        "AssistOcrSeconds",
        "ProbeSeconds",
        "TrimSeconds",
        "TotalSeconds",
    ] {
        put(&mut r, k, "0.000")
    }
    for k in [
        "EventCount",
        "SampledFrames",
        "OcrCoarseFrames",
        "OcrRefineFrames",
        "OcrGateSkippedFrames",
        "OcrRequests",
        "OcrSuccesses",
        "OcrCacheHits",
        "OcrSkipped",
        "RefineBudgetUsed",
        "AssistBudgetUsed",
    ] {
        put(&mut r, k, "0")
    }
    r
}
#[derive(Default, Clone, Copy)]
pub struct Timing {
    pub probe: f64,
    pub trim: f64,
    pub total: f64,
}
fn detection_fields(row: &mut Record, d: &Detection, t: Timing) {
    for (k, v) in [
        ("Target", d.target.clone()),
        ("EventSec", event(d.event_sec)),
        ("EventSecs", d.event_secs.clone()),
        ("EventKeys", d.event_key.clone()),
        ("EventWeapon", d.event_weapon.clone()),
        ("ContextRule", d.context_rule.clone()),
        ("PaddleText", d.text.clone()),
        ("PaddleScores", d.scores.clone()),
        ("OcrGateReason", d.gate_reason.clone()),
        ("TerminationReason", d.termination_reason.clone()),
    ] {
        put(row, k, v)
    }
    for (k, v) in [
        ("OcrSeconds", d.ocr_seconds),
        ("DetectSeconds", d.detect_seconds),
        ("OcrFrameSeconds", d.ocr_frame_seconds),
        ("RefineOcrSeconds", d.refine_ocr_seconds),
        ("AssistOcrSeconds", d.assist_ocr_seconds),
        ("ProbeSeconds", t.probe),
        ("TrimSeconds", t.trim),
        ("TotalSeconds", t.total),
    ] {
        put(row, k, fixed(v))
    }
    for (k, v) in [
        ("SampledFrames", d.sampled_count),
        ("OcrCoarseFrames", d.ocr_coarse_frames),
        ("OcrRefineFrames", d.ocr_refine_frames),
        ("OcrGateSkippedFrames", d.ocr_gate_skipped_frames),
        ("OcrRequests", d.ocr_requests),
        ("OcrSuccesses", d.ocr_successes),
        ("OcrCacheHits", d.ocr_cache_hits),
        ("OcrSkipped", d.ocr_skipped),
        ("RefineBudgetUsed", d.refine_budget_used),
        ("AssistBudgetUsed", d.assist_budget_used),
    ] {
        put(row, k, v)
    }
}
pub fn skipped_record(index: usize, path: &Path, d: &Detection, t: Timing) -> Record {
    let mut r = blank_record(
        index,
        path,
        d.duration_sec,
        "skipped",
        &d.method,
        &d.detector,
    );
    detection_fields(&mut r, d, t);
    put(
        &mut r,
        "EventCount",
        if d.event_sec.is_some() {
            d.event_count.as_str()
        } else {
            "0"
        },
    );
    if d.clip_before_sec != 0.0 {
        put(&mut r, "BeforeSec", fixed(d.clip_before_sec))
    }
    if d.clip_after_sec != 0.0 {
        put(&mut r, "AfterSec", fixed(d.clip_after_sec))
    }
    r
}
pub fn included_record(
    index: usize,
    path: &Path,
    d: &Detection,
    window: [f64; 2],
    encoder: &str,
    output: &str,
    t: Timing,
) -> Record {
    let mut r = blank_record(
        index,
        path,
        d.duration_sec,
        "included",
        &d.method,
        &d.detector,
    );
    detection_fields(&mut r, d, t);
    put(&mut r, "EventCount", &d.event_count);
    put(
        &mut r,
        "EventSecs",
        if d.event_secs.is_empty() {
            event(d.event_sec)
        } else {
            d.event_secs.clone()
        },
    );
    for (k, v) in [
        ("BeforeSec", d.clip_before_sec.max(0.0)),
        ("AfterSec", d.clip_after_sec.max(0.0)),
        ("KeepStartSec", window[0]),
        ("KeepEndSec", window[1]),
        ("KeepDurationSec", window[1] - window[0]),
    ] {
        put(&mut r, k, fixed(v))
    }
    put(&mut r, "Encoder", encoder);
    put(&mut r, "Output", output);
    r
}
fn get<'a>(row: &'a Record, key: &str) -> &'a str {
    row.get(key).map(String::as_str).unwrap_or("")
}
fn candidate_record(run_id: &str, row: &Record, cache_status: &str) -> Record {
    let mut r = Record::new();
    for k in CANDIDATE_COLUMNS {
        put(&mut r, k, get(row, k))
    }
    for (k, v) in [
        ("SchemaVersion", "1"),
        ("RunId", run_id),
        ("StartSec", get(row, "KeepStartSec")),
        ("EndSec", get(row, "KeepEndSec")),
        (
            "Score",
            get(row, "PaddleScores")
                .split(';')
                .next()
                .unwrap_or("")
                .trim(),
        ),
        ("GateReason", get(row, "OcrGateReason")),
        ("CacheStatus", cache_status),
    ] {
        put(&mut r, k, v)
    }
    let coarse = get(row, "OcrCoarseFrames").parse::<u64>().unwrap_or(0);
    let refine = get(row, "OcrRefineFrames").parse::<u64>().unwrap_or(0);
    put(
        &mut r,
        "SamplingDensity",
        if coarse + refine == 0 {
            "none"
        } else if refine > 0 {
            "dense"
        } else {
            "coarse"
        },
    );
    put(
        &mut r,
        "GateStatus",
        if get(row, "OcrGateReason") == "disabled" {
            "disabled"
        } else if !matches!(get(row, "OcrGateSkippedFrames"), "" | "0") {
            "skipped"
        } else {
            "passed"
        },
    );
    r
}
pub fn write_csv(path: &Path, columns: &[&str], records: &[Record]) -> io::Result<()> {
    crate::persistent_cache::atomic_write_with(path, |file| {
        let mut buffered = io::BufWriter::new(file);
        buffered.write_all(b"\xef\xbb\xbf")?;
        let mut writer = csv::WriterBuilder::new()
            .terminator(csv::Terminator::CRLF)
            .from_writer(buffered);
        writer.write_record(columns)?;
        for r in records {
            writer.write_record(columns.iter().map(|k| get(r, k)))?;
        }
        writer.flush()
    })
}
pub fn write_records(
    directory: &Path,
    run_id: &str,
    records: &[Record],
    cache_status: &BTreeMap<String, String>,
) -> io::Result<()> {
    write_csv(
        &directory.join("检测与裁剪记录.csv"),
        RECORD_COLUMNS,
        records,
    )?;
    let candidates = records
        .iter()
        .filter(|r| !get(r, "EventSec").is_empty())
        .map(|r| {
            candidate_record(
                run_id,
                r,
                cache_status
                    .get(get(r, "Name"))
                    .map(String::as_str)
                    .unwrap_or("miss"),
            )
        })
        .collect::<Vec<_>>();
    write_csv(
        &directory.join("candidate_events.csv"),
        CANDIDATE_COLUMNS,
        &candidates,
    )
}
/// Preserve the two historical Python JSON numeric extensions only when the
/// user explicitly supplies positive infinity. Ordinary runs remain strict JSON;
/// silently changing Infinity to serde_json's null would change field types.
/// No source/path text can match the unescaped, fixed object-key token.
#[cfg(feature = "onnx")]
pub(crate) fn encode_summary(
    value: &serde_json::Value,
    minimum: f64,
    molotov: f64,
) -> io::Result<String> {
    let mut text = serde_json::to_string(value).map_err(io::Error::other)?;
    for (field, number) in [("min_event_sec", minimum), ("molotov_elim_before", molotov)] {
        if number == f64::INFINITY {
            if !value[field].is_null() {
                return Err(io::Error::other("infinite summary metadata mismatch"));
            }
            let token = format!("\"{field}\":null");
            if !text.contains(&token) {
                return Err(io::Error::other("infinite summary field missing"));
            }
            text = text.replacen(&token, &format!("\"{field}\":Infinity"), 1);
        }
    }
    Ok(text)
}
pub fn write_json(path: &Path, value: &serde_json::Value) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
    crate::persistent_cache::atomic_write_bytes(path, &bytes)
}
pub fn write_text(path: &Path, text: &str) -> io::Result<()> {
    crate::persistent_cache::atomic_write_bytes(path, text.as_bytes())
}
pub fn counts(records: &[Record], field: &str) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for row in records {
        *counts.entry(get(row, field).to_owned()).or_default() += 1;
    }
    counts
}
pub fn source_total(records: &[Record], field: &str) -> f64 {
    let mut totals: BTreeMap<&str, f64> = BTreeMap::new();
    for row in records {
        let n = get(row, field).parse::<f64>().unwrap_or(0.0);
        let value = totals.entry(get(row, "Name")).or_default();
        *value = value.max(n);
    }
    totals.values().sum()
}
pub fn round3(n: f64) -> f64 {
    (n * 1000.0).round_ties_even() / 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    fn temp_dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pubg-reports-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn atomic_report_writes_replace_existing_and_leave_no_temp_files() {
        let dir = temp_dir("atomic-ok");
        let csv_path = dir.join("records.csv");
        let json_path = dir.join("profile.json");
        let summary_path = dir.join("summary.json");

        fs::write(&csv_path, b"old csv").unwrap();
        fs::write(&json_path, b"old json").unwrap();
        fs::write(&summary_path, b"old summary").unwrap();

        let mut row = Record::new();
        row.insert("Name".into(), "clip.mp4".into());
        write_csv(&csv_path, &["Name"], &[row]).unwrap();
        write_json(&json_path, &json!({"ok": true})).unwrap();
        write_text(&summary_path, "{\"summary\":1}").unwrap();

        let csv_bytes = fs::read(&csv_path).unwrap();
        assert!(csv_bytes.starts_with(b"\xef\xbb\xbf"));
        assert!(String::from_utf8_lossy(&csv_bytes).contains("clip.mp4"));
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&fs::read(&json_path).unwrap()).unwrap(),
            json!({"ok": true})
        );
        assert_eq!(
            fs::read_to_string(&summary_path).unwrap(),
            "{\"summary\":1}"
        );

        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            entries.len(),
            3,
            "unexpected leftover temp files: {entries:?}"
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn atomic_write_failure_preserves_existing_file_and_cleans_temp() {
        let dir = temp_dir("atomic-fail");
        let target = dir.join("existing.json");
        fs::write(&target, b"{\"preserved\":true}").unwrap();

        let err = crate::persistent_cache::atomic_write_with(&target, |file| {
            file.write_all(b"partial-corrupt")?;
            Err(io::Error::other("simulated write failure"))
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "simulated write failure");

        // Existing file must remain intact and not truncated.
        assert_eq!(fs::read(&target).unwrap(), b"{\"preserved\":true}");
        // Temporary file must be cleaned up.
        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["existing.json"]);

        // Replacing a directory fails; temp file must still be cleaned up.
        let dir_target = dir.join("as_dir");
        fs::create_dir(&dir_target).unwrap();
        assert!(write_json(&dir_target, &json!({"a": 1})).is_err());
        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            entries.len(),
            2,
            "unexpected leftover temp files: {entries:?}"
        );

        fs::remove_dir_all(dir).unwrap();
    }
}
