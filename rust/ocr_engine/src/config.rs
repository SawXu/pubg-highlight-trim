//! Public application configuration; CLI syntax remains compatible with the Python application.
use clap::{Parser, ValueEnum};
use serde::{Serialize, Serializer};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, Serialize, ValueEnum, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Target {
    SelfDeath,
    OwnKill,
    Both,
}
impl Target {
    pub fn code(self) -> &'static str {
        match self {
            Self::SelfDeath => "self-death",
            Self::OwnKill => "own-kill",
            Self::Both => "both",
        }
    }
}
#[derive(Clone, Copy, Debug, Serialize, ValueEnum, PartialEq, Eq)]
pub enum GameLanguage {
    #[value(name = "auto")]
    #[serde(rename = "auto")]
    Auto,
    #[value(name = "zh-Hans")]
    #[serde(rename = "zh-Hans")]
    SimplifiedChinese,
    #[value(name = "zh-Hant")]
    #[serde(rename = "zh-Hant")]
    TraditionalChinese,
    #[value(name = "en")]
    #[serde(rename = "en")]
    English,
}
impl GameLanguage {
    pub fn code(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::SimplifiedChinese => "zh-Hans",
            Self::TraditionalChinese => "zh-Hant",
            Self::English => "en",
        }
    }
}
#[derive(Clone, Copy, Debug, Serialize, ValueEnum, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ScanMode {
    Auto,
    Fast,
    Full,
}
#[derive(Clone, Copy, Debug, Serialize, ValueEnum, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SamplingMode {
    Fixed,
    Adaptive,
}
#[derive(Clone, Copy, Debug, Serialize, ValueEnum, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum GateMode {
    Full,
    Light,
    None,
}
impl GateMode {
    pub fn code(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Light => "light",
            Self::None => "none",
        }
    }
}
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum OcrProviderMode {
    Auto,
    Cpu,
    Directml,
    DirectmlOnly,
}
impl OcrProviderMode {
    pub fn code(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Cpu => "cpu",
            Self::Directml => "directml",
            Self::DirectmlOnly => "directml-only",
        }
    }
    pub fn provider(self) -> crate::Provider {
        match self {
            Self::Cpu => crate::Provider::Cpu,
            Self::Auto | Self::Directml | Self::DirectmlOnly => crate::Provider::DirectMl,
        }
    }
    pub fn allows_fallback(self) -> bool {
        matches!(self, Self::Auto | Self::Directml)
    }
}
fn ocr_provider(v: &str) -> Result<OcrProviderMode, String> {
    match v.trim().to_ascii_lowercase().as_str() {
        "auto" => Ok(OcrProviderMode::Auto),
        "cpu" | "default" => Ok(OcrProviderMode::Cpu),
        "directml" | "dml" => Ok(OcrProviderMode::Directml),
        "directml-only" | "dml-only" => Ok(OcrProviderMode::DirectmlOnly),
        _ => Err("expected one of: auto, cpu, directml, directml-only (alias: dml)".into()),
    }
}
fn ocr_width(v: &str) -> Result<i32, String> {
    v.parse::<i32>()
        .ok()
        .filter(|n| *n >= 0)
        .ok_or_else(|| "--ocr-width must be a non-negative integer".into())
}
fn ocr_device(v: &str) -> Result<i32, String> {
    v.parse::<i32>()
        .ok()
        .filter(|n| *n >= 0)
        .ok_or_else(|| "expected device id in 0..=2147483647".into())
}
fn ocr_threads(v: &str) -> Result<usize, String> {
    v.parse::<usize>()
        .ok()
        .filter(|n| *n >= 1)
        .ok_or_else(|| "expected a positive integer (>= 1)".into())
}
fn number(v: &str) -> Result<f64, String> {
    // argparse's float accepts surrounding whitespace, digit separators and
    // signed/case-insensitive NaN/Infinity. Finite checks belong to OcrConfig,
    // not the argument parser: moving them here changes exit 1 into exit 2.
    static FLOAT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        let digits = r"[0-9](?:_?[0-9])*";
        regex::Regex::new(&format!(r"(?i)^[+-]?(?:inf(?:inity)?|nan|(?:{digits}(?:\.(?:{digits})?)?|\.{digits})(?:e[+-]?{digits})?)$")).unwrap()
    });
    let value = v.trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c));
    if !FLOAT.is_match(value) {
        return Err("expected a number".into());
    }
    value
        .replace('_', "")
        .parse()
        .map_err(|_| "expected a number".into())
}
fn nonnegative(v: &str) -> Result<f64, String> {
    let n = number(v)?;
    if n < 0.0 {
        Err("value must be a non-negative number".into())
    } else {
        Ok(n)
    }
}
fn positive(v: &str) -> Result<f64, String> {
    let n = number(v)?;
    if n <= 0.0 {
        Err("value must be a positive number".into())
    } else {
        Ok(n)
    }
}
fn jobs(v: &str) -> Result<String, String> {
    if v.eq_ignore_ascii_case("auto") {
        return Ok("auto".into());
    };
    match v.parse::<usize>() {
        Ok(n) if n > 0 => Ok(n.to_string()),
        _ => Err("jobs must be auto or a positive integer".into()),
    }
}
fn roi(v: &str) -> Result<[f64; 4], String> {
    let p = v
        .split(',')
        .map(|s| number(s.trim()))
        .collect::<Result<Vec<_>, _>>()?;
    if p.len() == 4
        && 0.0 <= p[0]
        && p[0] < p[2]
        && p[2] <= 1.0
        && 0.0 <= p[1]
        && p[1] < p[3]
        && p[3] <= 1.0
    {
        Ok([p[0], p[1], p[2], p[3]])
    } else {
        Err("ROI values must be x1,y1,x2,y2 ratios in ascending order, between 0 and 1".into())
    }
}
fn window(v: &str) -> Result<[f64; 2], String> {
    let (a, b) = v
        .split_once(':')
        .ok_or("Window must be start:end seconds")?;
    let (a, b) = (number(a.trim())?, number(b.trim())?);
    if a < 0.0 || b <= a {
        Err("Window must satisfy 0 <= start < end".into())
    } else {
        Ok([a, b])
    }
}
fn serialize_merge<S: Serializer>(v: &Option<Option<PathBuf>>, s: S) -> Result<S::Ok, S::Error> {
    match v {
        None => s.serialize_none(),
        Some(None) => s.serialize_bool(true),
        Some(Some(p)) => p.serialize(s),
    }
}
#[derive(Clone, Debug, Parser, Serialize)]
#[command(
    name = "pubg-highlight-trim",
    bin_name = "pubg-highlight-trim",
    version,
    args_override_self = true,
    about = "Trim PUBG NVIDIA Highlight clips around OCR-detected knock/elimination events.",
    after_help = "\
Examples:
  # Scan a folder of NVIDIA Highlights and merge clips into an output folder
  pubg-highlight-trim \"D:\\Videos\\PUBG\" -o \"D:\\Clips\"

  # Dry-run on a single clip to inspect OCR detections without trimming
  pubg-highlight-trim clip.mp4 --dry-run --verbose

  # Keep only own kills, extend pre-roll to 8s, and preserve HDR
  pubg-highlight-trim \"D:\\Videos\\PUBG\" --target own-kill --before 8 --preserve-hdr"
)]
pub struct Config {
    /// Input video file or directory containing PUBG highlight clips (default: current directory).
    pub input: Option<PathBuf>,

    /// Explicit video file paths to process (bypasses directory target filtering).
    #[arg(long, num_args = 1.., action = clap::ArgAction::Set, conflicts_with = "input", help_heading = "Input")]
    pub files: Vec<PathBuf>,
    /// Recursively search subdirectories when scanning an input directory.
    #[arg(long, help_heading = "Input")]
    pub recursive: bool,
    /// Highlight event types to detect and keep.
    #[arg(long, value_enum, default_value = "both", help_heading = "Input")]
    pub target: Target,
    /// PUBG UI language for OCR matching (auto infers from filenames).
    #[arg(long, value_enum, default_value = "auto", help_heading = "Input")]
    pub game_lang: GameLanguage,
    /// CSV file with pre-computed candidate timestamps (in seconds) to guide scanning.
    #[arg(long, help_heading = "Input")]
    pub candidate_csv: Option<PathBuf>,
    /// Disable automatic lookup of a sibling candidate CSV file.
    #[arg(long, help_heading = "Input")]
    pub no_auto_candidate_csv: bool,

    /// Directory for trimmed clips, merged videos, and run reports.
    #[arg(short = 'o', long, help_heading = "Output")]
    pub output_dir: Option<PathBuf>,
    /// Merge trimmed clips into one video (optional output path; default on for multi-file runs).
    #[arg(long, num_args = 0..=1, conflicts_with = "no_merge", help_heading = "Output")]
    #[serde(serialize_with = "serialize_merge")]
    pub merge: Option<Option<PathBuf>>,
    /// Disable merging trimmed clips into a combined video.
    #[arg(long, help_heading = "Output")]
    pub no_merge: bool,
    /// Write separate merged videos for self-death and own-kill when --target is both.
    #[arg(long, help_heading = "Output")]
    pub split_merge_by_target: bool,
    /// Overwrite existing output directory and files instead of creating unique names.
    #[arg(short = 'y', long, help_heading = "Output")]
    pub overwrite: bool,
    /// Keep HDR PQ/HLG as HEVC Main10 instead of tone mapping to SDR BT.709.
    #[arg(long, help_heading = "Output")]
    pub preserve_hdr: bool,
    /// Archive processed source videos into the output directory after trimming (skipped in --dry-run).
    #[arg(long, help_heading = "Output")]
    pub move_originals: bool,
    /// Run OCR detection and write reports without trimming, merging, or moving originals.
    #[arg(long, alias = "scan-only", help_heading = "Output")]
    pub dry_run: bool,

    /// Seconds to include before each detected event.
    #[arg(long, alias = "seconds-before", default_value = "5", value_parser = number, allow_hyphen_values = true, help_heading = "Clip & Trim")]
    pub before: f64,
    /// Seconds to include after each detected event.
    #[arg(long, alias = "seconds-after", default_value = "1", value_parser = number, allow_hyphen_values = true, help_heading = "Clip & Trim")]
    pub after: f64,
    /// Minimum event timestamp in seconds; earlier detections are ignored.
    #[arg(long, default_value = "2", value_parser = number, allow_hyphen_values = true, help_heading = "Clip & Trim")]
    pub min_event_sec: f64,
    /// Seconds before a Molotov elimination event to start the clip.
    #[arg(long, default_value = "10", value_parser = number, allow_hyphen_values = true, help_heading = "Clip & Trim")]
    pub molotov_elim_before: f64,
    /// Concurrent OCR scan workers ("auto" or a positive integer).
    #[arg(long, default_value = "auto", value_parser = jobs, help_heading = "Clip & Trim")]
    pub jobs: String,
    /// Trim concurrency, independent of OCR jobs. Auto conservatively uses one worker.
    #[arg(long, default_value = "auto", value_parser = ["auto", "1", "2"], help_heading = "Clip & Trim")]
    pub trim_jobs: String,

    /// Scan coverage strategy: auto (fast if candidate CSV exists), fast, or full.
    #[arg(long, value_enum, default_value = "auto", help_heading = "Scan")]
    pub scan_mode: ScanMode,
    /// Extra priority scan window as start:end seconds (appended to default 31:43 and 45:53 windows).
    #[arg(long, value_name = "START:END", value_parser = window, help_heading = "Scan")]
    pub priority_window: Vec<[f64; 2]>,
    /// Start timestamp in seconds for OCR scanning.
    #[arg(long, default_value = "0", value_parser = nonnegative, allow_hyphen_values = true, help_heading = "Scan")]
    pub scan_start: f64,
    /// End timestamp in seconds for OCR scanning (default: end of video).
    #[arg(long, value_parser = positive, allow_hyphen_values = true, help_heading = "Scan")]
    pub scan_end: Option<f64>,
    /// Frame sampling interval in seconds during coarse full-video scan.
    #[arg(long, default_value = "4", value_parser = positive, allow_hyphen_values = true, help_heading = "Scan")]
    pub coarse_step: f64,
    /// Seconds to look back before each candidate timestamp.
    #[arg(long, default_value = "8", value_parser = nonnegative, allow_hyphen_values = true, help_heading = "Scan")]
    pub candidate_lookback: f64,
    /// Seconds to look ahead after each candidate timestamp.
    #[arg(long, default_value = "0.5", value_parser = nonnegative, allow_hyphen_values = true, help_heading = "Scan")]
    pub candidate_lookahead: f64,
    /// Frame sampling interval in seconds within candidate windows.
    #[arg(long, default_value = "4", value_parser = positive, allow_hyphen_values = true, help_heading = "Scan")]
    pub candidate_step: f64,
    /// Seconds before a coarse hit to refine event start time.
    #[arg(long, default_value = "6", value_parser = nonnegative, allow_hyphen_values = true, help_heading = "Scan")]
    pub refine_before: f64,
    /// Seconds after a coarse hit to refine event end time.
    #[arg(long, default_value = "0.4", value_parser = nonnegative, allow_hyphen_values = true, help_heading = "Scan")]
    pub refine_after: f64,
    /// Frame sampling interval in seconds during event refinement.
    #[arg(long, default_value = "0.5", value_parser = positive, allow_hyphen_values = true, help_heading = "Scan")]
    pub refine_step: f64,
    /// Frame sampling strategy: fixed interval or adaptive step (defaults to fixed, or adaptive with --fast-path).
    #[arg(long, value_enum, help_heading = "Scan")]
    pub sampling_mode: Option<SamplingMode>,
    /// Sampling interval in seconds used in adaptive mode near activity.
    #[arg(long, default_value = "0.5", value_parser = positive, help_heading = "Scan")]
    pub adaptive_step: f64,
    /// Window radius in seconds around activity for adaptive sampling.
    #[arg(long, default_value = "2", value_parser = nonnegative, help_heading = "Scan")]
    pub adaptive_window: f64,
    /// Convenience preset: enable adaptive sampling and default persistent scan cache; conflicts with --no-fast-path and --sampling-mode fixed.
    #[arg(long, conflicts_with = "no_fast_path", help_heading = "Scan")]
    pub fast_path: bool,
    /// Convenience preset: force fixed sampling and disable persistent scan cache; conflicts with --fast-path, --sampling-mode adaptive, and --cache-dir.
    #[arg(long, conflicts_with = "cache_dir", help_heading = "Scan")]
    pub no_fast_path: bool,
    /// Maximum number of frames to evaluate during refinement per event.
    #[arg(long, help_heading = "Scan")]
    pub refine_max_frames: Option<usize>,
    /// Maximum number of frames to evaluate during assist verification.
    #[arg(long, help_heading = "Scan")]
    pub assist_max_frames: Option<usize>,
    /// Maximum wall-clock seconds budget for refinement per video.
    #[arg(long, value_parser = nonnegative, help_heading = "Scan")]
    pub refine_max_seconds: Option<f64>,
    /// Maximum wall-clock seconds budget for assist verification per video.
    #[arg(long, value_parser = nonnegative, help_heading = "Scan")]
    pub assist_max_seconds: Option<f64>,

    /// Normalized crop region x1,y1,x2,y2 (ratios in 0..1) for HUD text OCR.
    #[arg(long, value_name = "X1,Y1,X2,Y2", default_value = "0.30,0.66,0.70,0.75", value_parser = roi, help_heading = "OCR")]
    pub roi: [f64; 4],
    /// Target width in pixels when resizing the cropped ROI before OCR.
    #[arg(
        long,
        default_value = "768",
        value_parser = ocr_width,
        allow_hyphen_values = true,
        help_heading = "OCR"
    )]
    pub ocr_width: i32,
    /// OCR inference mode (auto tries DirectML, falling back to CPU).
    #[arg(long, env = "PUBG_OCR_PROVIDER", default_value = "auto", value_parser = ocr_provider, help_heading = "OCR")]
    pub ocr_provider: OcrProviderMode,
    /// Inference device index; CLI overrides the legacy environment variable.
    #[arg(long, env = "PUBG_OCR_DIRECTML_DEVICE_ID", default_value = "0", value_parser = ocr_device, allow_hyphen_values = true, help_heading = "OCR")]
    pub ocr_device_id: i32,
    /// Intra-op CPU threads per OCR worker (positive integer; capped at runtime by CPU cores / --jobs).
    #[arg(long, env = "PUBG_OCR_THREADS", default_value = "1", value_parser = ocr_threads, help_heading = "OCR")]
    pub ocr_threads: usize,
    /// Maximum number of OCR inference calls allowed per video.
    #[arg(long, help_heading = "OCR")]
    pub ocr_max_calls: Option<usize>,
    /// Minimum time interval in seconds between consecutive OCR calls on a video.
    #[arg(long, default_value = "0", value_parser = nonnegative, help_heading = "OCR")]
    pub ocr_min_interval: f64,
    /// Disable the brightness pre-filter before running OCR on frames; conflicts with --brightness-gate-mode.
    #[arg(long, conflicts_with = "brightness_gate_mode", help_heading = "OCR")]
    pub no_brightness_gate: bool,
    /// Brightness gate strictness (defaults to light when enabled); conflicts with --no-brightness-gate.
    #[arg(
        long,
        alias = "gate-mode",
        value_enum,
        conflicts_with = "no_brightness_gate",
        help_heading = "OCR"
    )]
    pub brightness_gate_mode: Option<GateMode>,

    /// Directory for persistent OCR scan cache (independent of --fast-path; conflicts with --no-fast-path).
    #[arg(long, conflicts_with = "no_fast_path", help_heading = "Cache & Tools")]
    pub cache_dir: Option<PathBuf>,
    /// Path to the ffmpeg executable (defaults to bundled or PATH lookup).
    #[arg(long, help_heading = "Cache & Tools")]
    pub ffmpeg: Option<PathBuf>,
    /// Path to the ffprobe executable (defaults to bundled or PATH lookup).
    #[arg(long, help_heading = "Cache & Tools")]
    pub ffprobe: Option<PathBuf>,

    /// Print detailed configuration, per-file scan logs, and ffmpeg diagnostics.
    #[arg(long, help_heading = "Diagnostics")]
    pub verbose: bool,
    /// Suppress per-source INCLUDE/SKIP/PROFILE lines on stdout, keeping only PROGRESS and SUMMARY.
    #[arg(long, help_heading = "Diagnostics")]
    pub quiet: bool,
    /// Emit per-stage and per-file timing breakdowns to stdout.
    #[arg(long, help_heading = "Diagnostics")]
    pub profile: bool,
}
impl Config {
    /// argparse's append action retains its default windows when flags are supplied.
    pub fn priority_windows(&self) -> Vec<[f64; 2]> {
        let mut p = vec![[31.0, 43.0], [45.0, 53.0]];
        p.extend_from_slice(&self.priority_window);
        p
    }
    pub fn merge_enabled(&self, single_file: bool) -> bool {
        !self.no_merge && (self.merge.is_some() || !single_file)
    }
    pub fn split_targets(&self) -> bool {
        self.split_merge_by_target && self.target == Target::Both
    }
    pub fn validate_args(&self) -> Result<(), String> {
        if self.fast_path && self.sampling_mode == Some(SamplingMode::Fixed) {
            return Err(
                "error: the argument '--fast-path' cannot be used with '--sampling-mode fixed'"
                    .into(),
            );
        }
        if self.no_fast_path && self.sampling_mode == Some(SamplingMode::Adaptive) {
            return Err(
                "error: the argument '--no-fast-path' cannot be used with '--sampling-mode adaptive'"
                    .into(),
            );
        }
        Ok(())
    }
    pub fn effective_sampling(&self) -> SamplingMode {
        if let Some(mode) = self.sampling_mode {
            mode
        } else if self.fast_path {
            SamplingMode::Adaptive
        } else {
            SamplingMode::Fixed
        }
    }
    pub fn effective_cache_dir(&self, base_folder: &std::path::Path) -> Option<PathBuf> {
        if self.no_fast_path {
            None
        } else {
            self.cache_dir.clone().or_else(|| {
                self.fast_path
                    .then(|| base_folder.join(".pubg_highlight_trim_cache"))
            })
        }
    }
    pub fn effective_brightness_gate_mode(&self) -> GateMode {
        if self.no_brightness_gate {
            GateMode::None
        } else {
            self.brightness_gate_mode.unwrap_or(GateMode::Light)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Config;
    use clap::{error::ErrorKind, CommandFactory, Parser};
    use std::path::PathBuf;

    #[test]
    fn all_cli_arguments_have_help_text_and_sections() {
        let cmd = Config::command();
        let after_help = cmd
            .get_after_help()
            .map(|h| h.to_string())
            .unwrap_or_default();
        assert!(
            after_help.contains("Examples:"),
            "after_help should contain Examples:"
        );

        let mut checked = 0usize;
        for arg in cmd.get_arguments() {
            let id = arg.get_id().as_str();
            if id == "help" || id == "version" {
                continue;
            }
            let help = arg.get_help().map(|h| h.to_string()).unwrap_or_default();
            assert!(
                !help.trim().is_empty(),
                "CLI argument `{id}` is missing help text"
            );
            if arg.get_long().is_some() {
                assert!(
                    arg.get_help_heading().is_some(),
                    "CLI option `--{}` is missing a help_heading",
                    arg.get_long().unwrap()
                );
            }
            checked += 1;
        }
        assert!(
            checked >= 54,
            "expected at least 54 CLI arguments, found {checked}"
        );
    }

    #[test]
    fn no_brightness_gate_conflicts_with_brightness_gate_mode() {
        for args in [
            vec![
                "pubg-highlight-trim",
                "--no-brightness-gate",
                "--brightness-gate-mode",
                "full",
            ],
            vec![
                "pubg-highlight-trim",
                "--no-brightness-gate",
                "--gate-mode",
                "light",
            ],
        ] {
            let err = Config::try_parse_from(args).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::ArgumentConflict);
        }
    }

    #[test]
    fn effective_brightness_gate_mode_reflects_no_brightness_gate() {
        use super::GateMode;

        let default_cfg = Config::try_parse_from(["pubg-highlight-trim"]).unwrap();
        assert_eq!(
            default_cfg.effective_brightness_gate_mode(),
            GateMode::Light
        );
        assert_eq!(default_cfg.effective_brightness_gate_mode().code(), "light");

        let disabled_cfg =
            Config::try_parse_from(["pubg-highlight-trim", "--no-brightness-gate"]).unwrap();
        assert_eq!(
            disabled_cfg.effective_brightness_gate_mode(),
            GateMode::None
        );
        assert_eq!(disabled_cfg.effective_brightness_gate_mode().code(), "none");

        let full_cfg =
            Config::try_parse_from(["pubg-highlight-trim", "--brightness-gate-mode", "full"])
                .unwrap();
        assert_eq!(full_cfg.effective_brightness_gate_mode(), GateMode::Full);

        // Even when constructed programmatically with both set, no_brightness_gate wins cleanly.
        let mut programmatic = full_cfg;
        programmatic.no_brightness_gate = true;
        assert_eq!(
            programmatic.effective_brightness_gate_mode(),
            GateMode::None
        );
    }

    #[test]
    fn ocr_threads_parses_cli_and_rejects_invalid() {
        let prev = std::env::var_os("PUBG_OCR_THREADS");
        std::env::remove_var("PUBG_OCR_THREADS");

        let default_cfg = Config::try_parse_from(["pubg-highlight-trim"]).unwrap();
        assert_eq!(default_cfg.ocr_threads, 1);

        std::env::set_var("PUBG_OCR_THREADS", "3");
        let env_cfg = Config::try_parse_from(["pubg-highlight-trim"]).unwrap();
        assert_eq!(env_cfg.ocr_threads, 3);

        let cli_cfg =
            Config::try_parse_from(["pubg-highlight-trim", "--ocr-threads", "4"]).unwrap();
        assert_eq!(cli_cfg.ocr_threads, 4);

        assert!(Config::try_parse_from(["pubg-highlight-trim", "--ocr-threads", "0"]).is_err());
        assert!(Config::try_parse_from(["pubg-highlight-trim", "--ocr-threads", "abc"]).is_err());

        match prev {
            Some(v) => std::env::set_var("PUBG_OCR_THREADS", v),
            None => std::env::remove_var("PUBG_OCR_THREADS"),
        }
    }

    #[test]
    fn positional_input_conflicts_with_files() {
        for args in [
            vec!["pubg-highlight-trim", "video.mp4", "--files", "other.mp4"],
            vec![
                "pubg-highlight-trim",
                "--files",
                "other.mp4",
                "--",
                "video.mp4",
            ],
        ] {
            let err = Config::try_parse_from(&args).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::ArgumentConflict, "{args:?}");
        }
    }

    #[test]
    fn merge_optional_value_behavior_is_locked() {
        // Space-separated `--merge <path>` is part of the documented CLI contract,
        // so `--merge video.mp4` consumes `video.mp4` as the merge output path.
        let swallowed = Config::try_parse_from(["pubg-highlight-trim", "--merge", "video.mp4"])
            .expect("space-separated --merge <path> should parse");
        assert_eq!(swallowed.merge, Some(Some(PathBuf::from("video.mp4"))));
        assert_eq!(swallowed.input, None);

        // Passing positional input before `--merge`, or after `--`, keeps bare `--merge`.
        let before = Config::try_parse_from(["pubg-highlight-trim", "video.mp4", "--merge"])
            .expect("positional before --merge should parse");
        assert_eq!(before.merge, Some(None));
        assert_eq!(before.input, Some(PathBuf::from("video.mp4")));

        let after_sep =
            Config::try_parse_from(["pubg-highlight-trim", "--merge", "--", "video.mp4"])
                .expect("--merge -- <input> should parse");
        assert_eq!(after_sep.merge, Some(None));
        assert_eq!(after_sep.input, Some(PathBuf::from("video.mp4")));

        // Explicit `--merge=<path>` or `--merge <path> <input>` binds both cleanly.
        let with_eq =
            Config::try_parse_from(["pubg-highlight-trim", "--merge=out.mp4", "video.mp4"])
                .expect("--merge=<path> <input> should parse");
        assert_eq!(with_eq.merge, Some(Some(PathBuf::from("out.mp4"))));
        assert_eq!(with_eq.input, Some(PathBuf::from("video.mp4")));

        let with_space =
            Config::try_parse_from(["pubg-highlight-trim", "--merge", "out.mp4", "video.mp4"])
                .expect("--merge <path> <input> should parse");
        assert_eq!(with_space.merge, Some(Some(PathBuf::from("out.mp4"))));
        assert_eq!(with_space.input, Some(PathBuf::from("video.mp4")));
    }

    #[test]
    fn fast_path_sampling_mode_and_cache_dir_conflicts_and_decoupling() {
        use super::SamplingMode;
        let base = PathBuf::from("base");

        // Explicit --cache-dir with --no-fast-path is a clap ArgumentConflict.
        let err = Config::try_parse_from([
            "pubg-highlight-trim",
            "--cache-dir",
            "cache",
            "--no-fast-path",
        ])
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ArgumentConflict);

        // Explicit --fast-path --sampling-mode fixed is rejected by validate_args().
        let conflict_fast = Config::try_parse_from([
            "pubg-highlight-trim",
            "--fast-path",
            "--sampling-mode",
            "fixed",
        ])
        .unwrap();
        assert!(conflict_fast.validate_args().is_err());

        // Explicit --no-fast-path --sampling-mode adaptive is rejected by validate_args().
        let conflict_no_fast = Config::try_parse_from([
            "pubg-highlight-trim",
            "--no-fast-path",
            "--sampling-mode",
            "adaptive",
        ])
        .unwrap();
        assert!(conflict_no_fast.validate_args().is_err());

        // Consistent combinations are accepted.
        let fast_adaptive = Config::try_parse_from([
            "pubg-highlight-trim",
            "--fast-path",
            "--sampling-mode",
            "adaptive",
        ])
        .unwrap();
        assert!(fast_adaptive.validate_args().is_ok());
        assert_eq!(fast_adaptive.effective_sampling(), SamplingMode::Adaptive);

        let no_fast_fixed = Config::try_parse_from([
            "pubg-highlight-trim",
            "--no-fast-path",
            "--sampling-mode",
            "fixed",
        ])
        .unwrap();
        assert!(no_fast_fixed.validate_args().is_ok());
        assert_eq!(no_fast_fixed.effective_sampling(), SamplingMode::Fixed);

        // --sampling-mode adaptive works independently without --cache-dir or --fast-path.
        let adaptive_only =
            Config::try_parse_from(["pubg-highlight-trim", "--sampling-mode", "adaptive"]).unwrap();
        assert!(adaptive_only.validate_args().is_ok());
        assert_eq!(adaptive_only.effective_sampling(), SamplingMode::Adaptive);
        assert_eq!(adaptive_only.effective_cache_dir(&base), None);

        // --cache-dir works independently without --fast-path (keeps fixed sampling).
        let cache_only =
            Config::try_parse_from(["pubg-highlight-trim", "--cache-dir", "my-cache"]).unwrap();
        assert!(cache_only.validate_args().is_ok());
        assert_eq!(cache_only.effective_sampling(), SamplingMode::Fixed);
        assert_eq!(
            cache_only.effective_cache_dir(&base),
            Some(PathBuf::from("my-cache"))
        );

        // --fast-path alone enables adaptive sampling and default cache dir.
        let fast_only = Config::try_parse_from(["pubg-highlight-trim", "--fast-path"]).unwrap();
        assert!(fast_only.validate_args().is_ok());
        assert_eq!(fast_only.effective_sampling(), SamplingMode::Adaptive);
        assert_eq!(
            fast_only.effective_cache_dir(&base),
            Some(base.join(".pubg_highlight_trim_cache"))
        );
    }
}
