//! FFmpeg boundary: one software-decoded process per seek (ADR-0002).
use crate::frame::BgrFrame;
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug)]
pub enum MediaError {
    Io(io::Error),
    VideoUnreadable(String),
    InvalidInput(String),
    CommandFailed(String),
    RuntimeUnavailable(String),
    Timeout(Duration),
    Cancelled,
}
impl fmt::Display for MediaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "{e}"),
            Self::VideoUnreadable(s) => write!(f, "video unreadable: {s}"),
            Self::InvalidInput(s) | Self::CommandFailed(s) => f.write_str(s),
            Self::RuntimeUnavailable(s) => write!(f, "media runtime unavailable: {s}"),
            Self::Cancelled => f.write_str("Processing cancelled"),
            Self::Timeout(d) => write!(f, "ffmpeg timed out after {:.3}s", d.as_secs_f64()),
        }
    }
}
impl std::error::Error for MediaError {}
impl From<io::Error> for MediaError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

thread_local! {
    static TASK_STOP: std::cell::RefCell<Option<std::sync::Arc<std::sync::atomic::AtomicBool>>> = const { std::cell::RefCell::new(None) };
}
fn task_stopped() -> bool {
    TASK_STOP.with(|stop| {
        stop.borrow()
            .as_ref()
            .is_some_and(|stop| stop.load(std::sync::atomic::Ordering::Acquire))
    })
}
/// Bind a queue-local stop signal to media children on this dedicated worker.
#[cfg(feature = "onnx")]
pub(crate) fn with_task_stop<T>(
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    work: impl FnOnce() -> T,
) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TASK_STOP.with(|slot| *slot.borrow_mut() = None);
        }
    }
    TASK_STOP.with(|slot| *slot.borrow_mut() = Some(stop));
    let _reset = Reset;
    work()
}
fn stopped_error() -> MediaError {
    MediaError::CommandFailed("Trim queue stopped after a task failed".into())
}
/// Drain both pipes concurrently: raw BGR frames are larger than pipe capacity.
fn run(command: &mut Command, timeout: Duration, verbose: bool) -> Result<Output, MediaError> {
    if crate::cancellation::is_cancelled() {
        return Err(MediaError::Cancelled);
    }
    if task_stopped() {
        return Err(stopped_error());
    }
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let out = thread::spawn(move || {
        let mut b = Vec::new();
        stdout.read_to_end(&mut b).map(|_| b)
    });
    let err = thread::spawn(move || {
        let mut b = Vec::new();
        stderr.read_to_end(&mut b).map(|_| b)
    });
    let started = Instant::now();
    let result = loop {
        if crate::cancellation::is_cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            break Err(MediaError::Cancelled);
        }
        if task_stopped() {
            let _ = child.kill();
            let _ = child.wait();
            break Err(stopped_error());
        }
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if started.elapsed() < timeout => thread::sleep(Duration::from_millis(5)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(MediaError::Timeout(timeout));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(e.into());
            }
        }
    };
    let stdout = out
        .join()
        .map_err(|_| io::Error::other("stdout reader panicked"))??;
    let stderr = err
        .join()
        .map_err(|_| io::Error::other("stderr reader panicked"))??;
    if verbose {
        // Native diagnostics stay off stdout, including failed hardware attempts.
        let _ = io::stderr().lock().write_all(&stderr);
    }
    let status = result?;
    if let Some(code) = status.code().map(|code| code as u32) {
        let hint = match code {
            0xC0000135 => Some("a required DLL is missing"),
            0xC000007B => Some("bad executable/DLL image; installation may be corrupt"),
            0xC0000142 => Some("required DLL initialization failed"),
            _ => None,
        };
        if let Some(hint) = hint {
            return Err(MediaError::RuntimeUnavailable(format!(
                "{} could not start (0x{code:08X}): {hint}",
                command.get_program().to_string_lossy()
            )));
        }
    }
    // Windows NTSTATUS failures (including STATUS_DLL_NOT_FOUND) are not
    // FFmpeg reporting malformed input. Unix signal termination is likewise
    // a process/runtime failure, never a clean unreadable-video result.
    // FFmpeg also returns negative AVERROR values (e.g. -22 = EINVAL),
    // so sign alone cannot identify an NTSTATUS crash.
    let native_crash = cfg!(windows)
        && status
            .code()
            .is_some_and(|code| matches!((code as u32) & 0xffff_0000, 0xc000_0000 | 0x8000_0000));
    if status.code().is_none() || native_crash {
        return Err(MediaError::RuntimeUnavailable(format!(
            "{} exited with {status}: {}",
            command.get_program().to_string_lossy(),
            String::from_utf8_lossy(&stderr).trim()
        )));
    }
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}
fn probe_output(
    command: &mut Command,
    timeout: Duration,
    verbose: bool,
) -> Result<Output, MediaError> {
    let output = run(command, timeout, verbose)?;
    if output.status.code() == Some(1) {
        return Err(MediaError::VideoUnreadable(format!(
            "{} rejected input: {}",
            command.get_program().to_string_lossy(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    check_output(output)
}
fn check_output(output: Output) -> Result<Output, MediaError> {
    if output.status.success() {
        Ok(output)
    } else {
        Err(MediaError::CommandFailed(format!(
            "media command exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}
fn checked(command: &mut Command, timeout: Duration, verbose: bool) -> Result<Output, MediaError> {
    check_output(run(command, timeout, verbose)?)
}

#[derive(Debug, Clone)]
pub struct FfmpegTools {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
    /// Forward native media stderr only when explicitly enabled by the caller.
    pub verbose: bool,
}
#[derive(Debug, Clone, PartialEq)]
pub struct VideoInfo {
    pub width: u32,
    pub height: u32,
    pub duration: f64,
}
#[derive(Debug, Clone, PartialEq)]
pub struct SourceMetadata {
    pub width: u32,
    pub height: u32,
    pub duration: f64,
    pub codec_name: Option<String>,
}

impl FfmpegTools {
    /// Best-effort diagnostics only; never reclassify a source as unreadable.
    pub fn version_token(&self) -> Option<String> {
        let output = checked(
            Command::new(&self.ffmpeg).arg("-version"),
            Duration::from_secs(10),
            false,
        )
        .ok()?;
        let text = String::from_utf8_lossy(&output.stdout);
        let token = text
            .strip_prefix("ffmpeg version ")?
            .split_whitespace()
            .next()?;
        safe_token(token)
    }
    pub fn source_codec(&self, path: &Path) -> Option<String> {
        let output = checked(
            Command::new(&self.ffprobe)
                .args([
                    "-v",
                    "error",
                    "-select_streams",
                    "v:0",
                    "-show_entries",
                    "stream=codec_name",
                    "-of",
                    "default=noprint_wrappers=1:nokey=1",
                ])
                .arg(path),
            Duration::from_secs(10),
            false,
        )
        .ok()?;
        safe_token(String::from_utf8_lossy(&output.stdout).trim())
    }
}
fn safe_token(token: &str) -> Option<String> {
    (!token.is_empty()
        && token.len() <= 128
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b)))
    .then(|| token.to_owned())
}

#[derive(Default)]
struct SourceVideoFormat {
    hdr_transfer: Option<String>,
    ten_bit: bool,
    color_options: Vec<String>,
    stream_options: Vec<(String, String)>,
}
impl SourceVideoFormat {
    fn tone_map_filter(&self) -> String {
        let color = |flag: &str, fallback: &str| {
            self.color_options
                .chunks_exact(2)
                .find(|pair| pair[0] == flag)
                .map(|pair| pair[1].as_str())
                .unwrap_or(fallback)
                .to_owned()
        };
        // HDR without gamut/matrix tags is conventionally BT.2020, not BT.709.
        // Keep 100 nit linear units throughout. After linearization FFmpeg can no longer
        // infer the PQ peak from the transfer tag and otherwise falls back to 1000 nit.
        // Use the full PQ signal range (10000 nit), or the 1000 nit HLG reference
        // display used by zscale. A fixed shoulder also avoids metadata-dependent jumps.
        // Hable reserves highlight headroom; Mobius made diffuse white nearly white.
        // Scale RGB together without the old >200 nit mix towards gray. Out-of-gamut
        // BT.2020 colors still clip at the final BT.709 conversion.
        let peak = if self.hdr_transfer.as_deref() == Some("smpte2084") {
            100
        } else {
            10
        };
        format!(
            "zscale=pin={}:tin={}:min={}:rin={}:t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,tonemap=tonemap=hable:desat=0:peak={peak},zscale=t=bt709:m=bt709:r=limited,format=yuv420p,sidedata=mode=delete",
            color("-color_primaries", "bt2020"),
            self.hdr_transfer.as_deref().unwrap(),
            color("-colorspace", "bt2020nc"),
            color("-color_range", "limited"),
        )
    }

    /// Color metadata flags valid for YUV output streams (`yuv420p`, `yuv420p10le`, `p010le`).
    /// RGB/GBR matrix coefficients (`gbr`, `rgb`) are invalid for YUV output, and FFmpeg
    /// rejects `-colorspace gbr` with `EINVAL` (`Undefined constant or missing '(' in 'gbr'`).
    fn yuv_output_color_options(&self) -> Vec<String> {
        let mut options = Vec::with_capacity(self.color_options.len());
        for pair in self.color_options.chunks_exact(2) {
            if pair[0] == "-colorspace" && matches!(pair[1].as_str(), "gbr" | "rgb") {
                continue;
            }
            options.extend_from_slice(pair);
        }
        options
    }
}

const NVENC_OPTIONS: &[&str] = &["-preset", "p4", "-rc", "vbr", "-cq", "22", "-b:v", "0"];

#[derive(Debug, Clone, serde::Serialize)]
pub struct EncoderDiagnostics {
    pub capability: &'static str,
    pub probe_seconds: f64,
    pub fallback_reason: Option<&'static str>,
    pub production_fallbacks: usize,
}

/// Owned by one application run. Never global: a later run re-evaluates the GPU.
#[derive(Clone)]
pub struct TrimEncoder {
    tools: FfmpegTools,
    diagnostics: EncoderDiagnostics,
    preserve_hdr: bool,
}
impl TrimEncoder {
    pub fn new(tools: &FfmpegTools) -> Self {
        Self {
            tools: tools.clone(),
            preserve_hdr: false,
            diagnostics: EncoderDiagnostics {
                capability: "not_probed",
                probe_seconds: 0.0,
                fallback_reason: None,
                production_fallbacks: 0,
            },
        }
    }
    /// Opt in to the existing HDR Main10 output path. SDR behavior is unchanged.
    pub fn with_preserve_hdr(mut self, preserve: bool) -> Self {
        self.preserve_hdr = preserve;
        self
    }
    #[cfg(feature = "onnx")]
    pub(crate) fn record_parallel_codec(&mut self, codec: &str) {
        if self.diagnostics.capability == "available" && matches!(codec, "libx264" | "libx265") {
            self.diagnostics.production_fallbacks += 1;
            self.diagnostics.fallback_reason = Some("production_nvenc_failed");
        }
    }
    pub fn diagnostics(&self) -> &EncoderDiagnostics {
        &self.diagnostics
    }
    /// Probe separately so callers never charge capability discovery to clip encoding.
    pub fn ensure_capability(&mut self) -> Result<(), MediaError> {
        if self.diagnostics.capability != "not_probed" {
            return Ok(());
        }
        crate::cancellation::check().map_err(|_| MediaError::Cancelled)?;
        let started = Instant::now();
        // Reuse owned staging cleanup, but never publish a capability artifact.
        let destination =
            std::env::temp_dir().join(format!("pubg-nvenc-{}.mp4", std::process::id()));
        let staging = crate::media_output::MediaOutput::reserve(&destination, true, &[])?;
        let result = checked(
            Command::new(&self.tools.ffmpeg)
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    "color=black:size=320x240:rate=30",
                    "-t",
                    "0.1",
                    "-map",
                    "0:v:0",
                    "-c:v",
                    "h264_nvenc",
                ])
                .args(NVENC_OPTIONS)
                .args([
                    "-profile:v",
                    "high",
                    "-pix_fmt",
                    "yuv420p",
                    "-movflags",
                    "+faststart",
                ])
                .arg(staging.temporary()),
            Duration::from_secs(15),
            self.tools.verbose,
        );
        self.diagnostics.probe_seconds = started.elapsed().as_secs_f64();
        match result {
            Ok(_) => self.diagnostics.capability = "available",
            Err(MediaError::Cancelled) => return Err(MediaError::Cancelled),
            Err(_) => {
                self.diagnostics.capability = "unavailable";
                // Fixed codes only; native stderr can contain private paths.
                self.diagnostics.fallback_reason = Some("capability_probe_failed");
            }
        }
        Ok(())
    }
    pub fn trim_clip(
        &mut self,
        src: &Path,
        out: &Path,
        start: f64,
        length: f64,
    ) -> Result<&'static str, MediaError> {
        self.ensure_capability()?;
        let nvenc = self.diagnostics.capability == "available";
        let codec =
            self.tools
                .trim_clip_with_encoder(src, out, start, length, nvenc, self.preserve_hdr)?;
        if nvenc && matches!(codec, "libx264" | "libx265") {
            self.diagnostics.production_fallbacks += 1;
            self.diagnostics.fallback_reason = Some("production_nvenc_failed");
        }
        Ok(codec)
    }
}

const MIN_FFMPEG_RELEASE: (u32, u32) = (4, 4);
const MIN_FFMPEG_GIT_REV: u64 = 101_000;
const MIN_FFMPEG_GIT_YEAR: u32 = 2021;

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParsedFfmpegVersion {
    Release { major: u32, minor: u32 },
    GitRev(u64),
    GitDate { year: u32, month: u32, day: u32 },
}

impl ParsedFfmpegVersion {
    fn parse(token: &str) -> Option<Self> {
        if let Some(rest) = token.strip_prefix("N-") {
            let rev = rest.split('-').next()?.parse::<u64>().ok()?;
            return Some(Self::GitRev(rev));
        }
        let date_str = token.strip_prefix("git-").unwrap_or(token);
        let date_parts: Vec<&str> = date_str.split('-').collect();
        if date_parts.len() >= 4
            && date_parts[0].len() == 4
            && date_parts[1].len() == 2
            && date_parts[2].len() == 2
            && (token.starts_with("git-") || date_parts[3] == "git")
        {
            if let (Ok(year), Ok(month), Ok(day)) = (
                date_parts[0].parse::<u32>(),
                date_parts[1].parse::<u32>(),
                date_parts[2].parse::<u32>(),
            ) {
                return Some(Self::GitDate { year, month, day });
            }
        }
        let stripped = token
            .strip_prefix('n')
            .or_else(|| token.strip_prefix('v'))
            .unwrap_or(token);
        let mut nums = stripped.split('.');
        let major_str = nums.next()?;
        let minor_part = nums.next()?;
        let minor_digits: String = minor_part
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if minor_digits.is_empty() {
            return None;
        }
        let major = major_str.parse::<u32>().ok()?;
        let minor = minor_digits.parse::<u32>().ok()?;
        Some(Self::Release { major, minor })
    }

    fn meets_minimum(&self) -> bool {
        match *self {
            Self::Release { major, minor } => (major, minor) >= MIN_FFMPEG_RELEASE,
            Self::GitRev(rev) => rev >= MIN_FFMPEG_GIT_REV,
            Self::GitDate { year, .. } => year >= MIN_FFMPEG_GIT_YEAR,
        }
    }

    fn is_compatible_with(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Release { major: a, .. }, Self::Release { major: b, .. }) => a == b,
            (Self::GitRev(a), Self::GitRev(b)) => a == b,
            (
                Self::GitDate {
                    year: y1,
                    month: m1,
                    day: d1,
                },
                Self::GitDate {
                    year: y2,
                    month: m2,
                    day: d2,
                },
            ) => (y1, m1, d1) == (y2, m2, d2),
            _ => false,
        }
    }
}

fn probe_tool_version(
    tool_name: &str,
    path: &Path,
    allow_ffmpeg_header: bool,
) -> Result<Option<(String, ParsedFfmpegVersion)>, MediaError> {
    let output = checked(
        Command::new(path).arg("-version"),
        Duration::from_secs(10),
        false,
    )
    .map_err(|err| match err {
        MediaError::RuntimeUnavailable(_) | MediaError::Cancelled | MediaError::Timeout(_) => err,
        other => MediaError::RuntimeUnavailable(format!(
            "Failed to execute {tool_name} at {}: {other}",
            path.display()
        )),
    })?;
    let text = String::from_utf8_lossy(&output.stdout);
    let prefix = format!("{tool_name} version ");
    let first_line = text.lines().next().unwrap_or("").trim();
    let rest = first_line
        .strip_prefix(&prefix)
        .or_else(|| {
            allow_ffmpeg_header
                .then(|| first_line.strip_prefix("ffmpeg version "))
                .flatten()
        })
        .ok_or_else(|| {
            MediaError::RuntimeUnavailable(format!(
                "Could not parse {tool_name} version from {}: unexpected `-version` output",
                path.display()
            ))
        })?;
    let Some(token) = rest.split_whitespace().next().and_then(safe_token) else {
        return Ok(None);
    };
    let Some(parsed) = ParsedFfmpegVersion::parse(&token) else {
        return Ok(None);
    };
    if !parsed.meets_minimum() {
        return Err(MediaError::RuntimeUnavailable(format!(
            "{tool_name} version {token} at {} is too old; FFmpeg {}.{} or newer is required",
            path.display(),
            MIN_FFMPEG_RELEASE.0,
            MIN_FFMPEG_RELEASE.1
        )));
    }
    Ok(Some((token, parsed)))
}

fn validate_tool_versions(ffmpeg: &Path, ffprobe: &Path) -> Result<(), MediaError> {
    let same_binary = ffmpeg == ffprobe;
    let ffmpeg_ver = probe_tool_version("ffmpeg", ffmpeg, false)?;
    let ffprobe_ver = probe_tool_version("ffprobe", ffprobe, same_binary)?;
    if let (Some((ffmpeg_token, ffmpeg_parsed)), Some((ffprobe_token, ffprobe_parsed))) =
        (ffmpeg_ver, ffprobe_ver)
    {
        if !ffmpeg_parsed.is_compatible_with(&ffprobe_parsed) {
            return Err(MediaError::RuntimeUnavailable(format!(
                "ffmpeg ({ffmpeg_token} at {}) and ffprobe ({ffprobe_token} at {}) versions do not match; ensure both binaries come from the same FFmpeg installation",
                ffmpeg.display(),
                ffprobe.display()
            )));
        }
    }
    Ok(())
}

/// Search explicit path, release roots, environment directory, PATH, then Shutter Encoder.
pub fn find_binary(name: &str, explicit: Option<&Path>) -> Result<PathBuf, MediaError> {
    if let Some(path) = explicit {
        if !path.exists() {
            return Err(MediaError::InvalidInput(format!(
                "Explicit {name} path does not exist: {}",
                path.display()
            )));
        }
        if !path.is_file() {
            return Err(MediaError::InvalidInput(format!(
                "Explicit {name} path is not a file: {}",
                path.display()
            )));
        }
        return Ok(path.into());
    }
    let mut roots = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            roots.push(parent.to_path_buf());
        }
    }
    // Source-run crate root is also a runtime root, matching Python runtime_roots.
    roots.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."));
    let mut dirs = Vec::new();
    for root in roots {
        for suffix in ["vendor/ffmpeg", "ffmpeg", "_internal/vendor/ffmpeg"] {
            dirs.push(root.join(suffix));
        }
    }
    if let Some(dir) = std::env::var_os("PUBG_HIGHLIGHT_TRIM_FFMPEG_DIR") {
        dirs.push(dir.into());
    }
    if let Some(path) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path));
    }
    dirs.extend([
        PathBuf::from(r"C:\Program Files\Shutter Encoder\app\Library"),
        PathBuf::from(r"C:\Program Files\Shutter Encoder\Library"),
    ]);
    for dir in dirs {
        let path = dir.join(name);
        if path.is_file() {
            return Ok(path);
        }
    }
    Err(MediaError::InvalidInput(format!("Could not find {name}. Release builds should bundle it; for source runs pass an explicit path or set PUBG_HIGHLIGHT_TRIM_FFMPEG_DIR.")))
}
impl FfmpegTools {
    pub fn discover(ffmpeg: Option<&Path>, ffprobe: Option<&Path>) -> Result<Self, MediaError> {
        let ffmpeg = find_binary("ffmpeg.exe", ffmpeg)?;
        let ffprobe = find_binary("ffprobe.exe", ffprobe)?;
        validate_tool_versions(&ffmpeg, &ffprobe)?;
        Ok(Self {
            ffmpeg,
            ffprobe,
            verbose: false,
        })
    }
    fn dimensions(&self, path: &Path) -> Result<(u32, u32), MediaError> {
        self.dimensions_with_timeout(path, Duration::from_secs(60))
    }
    fn dimensions_with_timeout(
        &self,
        path: &Path,
        timeout: Duration,
    ) -> Result<(u32, u32), MediaError> {
        let output = probe_output(
            Command::new(&self.ffprobe)
                .args([
                    "-v",
                    "error",
                    "-select_streams",
                    "v:0",
                    "-show_entries",
                    "stream=width,height",
                    "-of",
                    "csv=p=0",
                ])
                .arg(path),
            timeout,
            self.verbose,
        )?;
        let text = String::from_utf8_lossy(&output.stdout);
        let parts: Vec<_> = text.lines().next().unwrap_or("").split(',').collect();
        let dimensions = (
            parts.first().and_then(|s| s.parse::<u32>().ok()),
            parts.get(1).and_then(|s| s.parse::<u32>().ok()),
        );
        match dimensions {
            (Some(w), Some(h)) if w > 0 && h > 0 => Ok((w, h)),
            _ => Err(MediaError::VideoUnreadable(format!(
                "ffprobe reported invalid dimensions for {}",
                path.display()
            ))),
        }
    }
    pub fn duration_sec(&self, path: &Path) -> Result<f64, MediaError> {
        self.duration_with_timeout(path, Duration::from_secs(60))
    }
    fn duration_with_timeout(&self, path: &Path, timeout: Duration) -> Result<f64, MediaError> {
        let output = probe_output(
            Command::new(&self.ffprobe)
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "format=duration",
                    "-of",
                    "default=nw=1:nk=1",
                ])
                .arg(path),
            timeout,
            self.verbose,
        )?;
        let duration = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse::<f64>()
            .ok();
        duration
            .filter(|d| d.is_finite() && *d >= 0.0)
            .ok_or_else(|| {
                MediaError::VideoUnreadable(format!("invalid duration for {}", path.display()))
            })
    }
    pub fn probe(&self, path: &Path) -> Result<VideoInfo, MediaError> {
        self.probe_with_timeout(path, Duration::from_secs(60))
    }
    /// Bound each FFprobe child; timeouts and system failures remain fatal.
    pub fn probe_with_timeout(
        &self,
        path: &Path,
        timeout: Duration,
    ) -> Result<VideoInfo, MediaError> {
        let meta = self.probe_metadata_with_timeout(path, timeout)?;
        Ok(VideoInfo {
            width: meta.width,
            height: meta.height,
            duration: meta.duration,
        })
    }
    /// Single ffprobe call returning codec, dimensions, and container duration.
    pub fn probe_metadata(&self, path: &Path) -> Result<SourceMetadata, MediaError> {
        self.probe_metadata_with_timeout(path, Duration::from_secs(60))
    }
    pub fn probe_metadata_with_timeout(
        &self,
        path: &Path,
        timeout: Duration,
    ) -> Result<SourceMetadata, MediaError> {
        let output = probe_output(
            Command::new(&self.ffprobe)
                .args([
                    "-v",
                    "error",
                    "-select_streams",
                    "v:0",
                    "-show_entries",
                    "stream=codec_name,width,height:format=duration",
                    "-of",
                    "default=noprint_wrappers=1",
                ])
                .arg(path),
            timeout,
            self.verbose,
        )?;
        parse_merged_probe_output(&String::from_utf8_lossy(&output.stdout), path)
    }
    /// Probe the selected video stream before choosing a compatible output format.
    fn source_video_format(&self, path: &Path) -> Result<SourceVideoFormat, MediaError> {
        let output = probe_output(
            Command::new(&self.ffprobe)
                .args([
                    "-v", "error", "-select_streams", "v:0", "-show_entries",
                    "stream=pix_fmt,bits_per_raw_sample,color_primaries,color_transfer,color_space,color_range,codec_name,width,height",
                    "-of", "default=noprint_wrappers=1",
                ])
                .arg(path),
            Duration::from_secs(60),
            self.verbose,
        )?;
        let mut format = SourceVideoFormat::default();
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            format.ten_bit |= match key {
                "pix_fmt" => value.contains("10"),
                "bits_per_raw_sample" => value.parse::<u32>().ok() == Some(10),
                _ => false,
            };
            if key == "color_transfer" && matches!(value, "smpte2084" | "arib-std-b67") {
                format.hdr_transfer = Some(value.to_owned());
            }
            if matches!(key, "codec_name" | "width" | "height" | "pix_fmt") {
                format
                    .stream_options
                    .push((key.to_owned(), value.to_owned()));
            }
            let flag = match key {
                "color_primaries" => "-color_primaries",
                "color_transfer" => "-color_trc",
                "color_space" => "-colorspace",
                "color_range" => "-color_range",
                _ => continue,
            };
            if !matches!(value, "unknown" | "unspecified" | "N/A") {
                if let Some(value) = safe_token(value) {
                    format.color_options.extend([flag.to_owned(), value]);
                }
            }
        }
        Ok(format)
    }
    /// Only the caller's event window is encoded, never a full-length copy.
    pub fn trim_clip(
        &self,
        src: &Path,
        out: &Path,
        start: f64,
        length: f64,
    ) -> Result<&'static str, MediaError> {
        self.trim_clip_with_encoder(src, out, start, length, true, false)
    }
    fn trim_clip_with_encoder(
        &self,
        src: &Path,
        out: &Path,
        start: f64,
        length: f64,
        nvenc: bool,
        preserve_hdr: bool,
    ) -> Result<&'static str, MediaError> {
        if !start.is_finite() || start < 0.0 || !length.is_finite() || length <= 0.0 {
            return Err(MediaError::InvalidInput("invalid trim window".into()));
        }
        ensure_distinct(src, out)?;
        create_parent(out)?;
        let format = self.source_video_format(src)?;
        let tone_map = format.hdr_transfer.is_some() && !preserve_hdr;
        let main10 = !tone_map && (format.ten_bit || format.hdr_transfer.is_some());
        let filter = tone_map.then(|| format.tone_map_filter());
        let color_options = if tone_map {
            vec![
                "-color_primaries".into(),
                "bt709".into(),
                "-color_trc".into(),
                "bt709".into(),
                "-colorspace".into(),
                "bt709".into(),
                "-color_range".into(),
                "tv".into(),
            ]
        } else {
            format.yuv_output_color_options()
        };
        let codecs = if main10 {
            ["hevc_nvenc", "libx265"]
        } else {
            ["h264_nvenc", "libx264"]
        };
        for (hardware, codec) in [(true, codecs[0]), (false, codecs[1])] {
            if hardware && !nvenc {
                continue;
            }
            let mut options = if hardware {
                NVENC_OPTIONS.to_vec()
            } else {
                vec!["-preset", "veryfast", "-crf", "20"]
            };
            if main10 {
                options.extend([
                    "-profile:v",
                    "main10",
                    "-pix_fmt",
                    if hardware { "p010le" } else { "yuv420p10le" },
                    "-tag:v",
                    "hvc1",
                ]);
            } else {
                options.extend(["-profile:v", "high", "-pix_fmt", "yuv420p"]);
            }
            if let Some(filter) = &filter {
                options.extend(["-vf", filter.as_str(), "-map_metadata", "-1"]);
            }
            let result = checked(
                Command::new(&self.ffmpeg)
                    .args([
                        "-hide_banner",
                        "-loglevel",
                        "error",
                        "-y",
                        "-ss",
                        &format!("{start:.3}"),
                        "-i",
                    ])
                    .arg(src)
                    .args([
                        "-t",
                        &format!("{length:.3}"),
                        "-map",
                        "0:v:0",
                        "-map",
                        "0:a:0?",
                        "-c:v",
                        codec,
                    ])
                    .args(options)
                    .args(&color_options)
                    .args(["-c:a", "aac", "-b:a", "192k", "-movflags", "+faststart"])
                    .arg(out),
                Duration::from_secs(3600),
                self.verbose,
            );
            match result {
                Ok(_) => return Ok(codec),
                Err(MediaError::Cancelled) => return Err(MediaError::Cancelled),
                // Python's encoder fallback also covered GPU/native startup failures.
                // A shared runtime failure is still returned by the software attempt.
                Err(error) if task_stopped() => return Err(error),
                Err(_) if hardware => continue,
                Err(error) => return Err(error),
            }
        }
        unreachable!()
    }
    pub fn concat_clips(
        &self,
        clips: &[PathBuf],
        final_path: &Path,
    ) -> Result<PathBuf, MediaError> {
        if clips.is_empty() {
            return Err(MediaError::InvalidInput("no clips to merge".into()));
        }
        for clip in clips {
            ensure_distinct(clip, final_path)?;
        }
        // Concat stream-copy cannot reconcile different codecs, bit depths or HDR
        // transfer functions. Fail before writing a misleading mixed-color output.
        let mut first = self.source_video_format(&clips[0])?;
        for clip in &clips[1..] {
            let next = self.source_video_format(clip)?;
            let conflicting_color = first.color_options.chunks_exact(2).any(|pair| {
                next.color_options
                    .chunks_exact(2)
                    .any(|other| pair[0] == other[0] && pair[1] != other[1])
            });
            if first.stream_options != next.stream_options
                || first.hdr_transfer != next.hdr_transfer
                || conflicting_color
            {
                return Err(MediaError::InvalidInput(
                    "Cannot merge incompatible video formats (codec, dimensions, bit depth or color). Disable merge or use matching sources; HDR is converted to SDR by default.".into(),
                ));
            }
            // Unknown SDR tags are compatible with known tags, but retain the
            // known values so a later clip cannot introduce a conflicting gamut.
            for pair in next.color_options.chunks_exact(2) {
                if !first
                    .color_options
                    .chunks_exact(2)
                    .any(|known| known[0] == pair[0])
                {
                    first.color_options.extend_from_slice(pair);
                }
            }
        }
        create_parent(final_path)?;
        let list_path = final_path.with_extension("concat.txt");
        let mut list = String::new();
        for clip in clips {
            ensure_distinct(clip, &list_path)?;
            let absolute = fs::canonicalize(clip)?;
            let text = absolute.to_string_lossy();
            // FFmpeg does not accept the Windows extended-length prefix in concat lists.
            let text = text
                .strip_prefix(r"\\?\")
                .unwrap_or(&text)
                .replace('\\', "/");
            if text.contains(['\n', '\r']) {
                return Err(MediaError::InvalidInput("newline in clip path".into()));
            }
            list.push_str(&format!("file '{}'\n", text.replace('\'', "'\\''")));
        }
        fs::write(&list_path, list)?;
        checked(
            Command::new(&self.ffmpeg)
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-y",
                    "-f",
                    "concat",
                    "-safe",
                    "0",
                    "-i",
                ])
                .arg(&list_path)
                // Stream copy preserves HEVC's hvc1 tag and color metadata, as well as SDR.
                .args(["-c", "copy", "-movflags", "+faststart"])
                .arg(final_path),
            Duration::from_secs(3600),
            self.verbose,
        )?;
        Ok(list_path)
    }
}
fn parse_merged_probe_output(stdout: &str, path: &Path) -> Result<SourceMetadata, MediaError> {
    let mut width: Option<u32> = None;
    let mut height: Option<u32> = None;
    let mut duration: Option<f64> = None;
    let mut codec_name: Option<String> = None;
    for line in stdout.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "width" if width.is_none() => {
                width = value.parse::<u32>().ok().filter(|&w| w > 0);
            }
            "height" if height.is_none() => {
                height = value.parse::<u32>().ok().filter(|&h| h > 0);
            }
            "duration" if duration.is_none() => {
                duration = value
                    .parse::<f64>()
                    .ok()
                    .filter(|d| d.is_finite() && *d >= 0.0);
            }
            "codec_name" if codec_name.is_none() => {
                if !matches!(value, "" | "unknown" | "N/A") {
                    codec_name = safe_token(value);
                }
            }
            _ => {}
        }
    }
    let (Some(width), Some(height)) = (width, height) else {
        return Err(MediaError::VideoUnreadable(format!(
            "ffprobe reported invalid dimensions for {}",
            path.display()
        )));
    };
    let Some(duration) = duration else {
        return Err(MediaError::VideoUnreadable(format!(
            "invalid duration for {}",
            path.display()
        )));
    };
    Ok(SourceMetadata {
        width,
        height,
        duration,
        codec_name,
    })
}

fn create_parent(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    Ok(())
}
fn ensure_distinct(src: &Path, out: &Path) -> Result<(), MediaError> {
    if out.exists() && same_file::is_same_file(src, out)? {
        return Err(MediaError::InvalidInput(
            "output must not overwrite source".into(),
        ));
    }
    let absolute = |p: &Path| -> io::Result<OsString> {
        let p = if p.exists() {
            fs::canonicalize(p)?
        } else {
            let p = std::path::absolute(p)?;
            if let (Some(parent), Some(name)) = (p.parent(), p.file_name()) {
                if parent.exists() {
                    fs::canonicalize(parent)?.join(name)
                } else {
                    p
                }
            } else {
                p
            }
        };
        Ok(p.into_os_string())
    };
    if absolute(src)?
        .to_string_lossy()
        .eq_ignore_ascii_case(&absolute(out)?.to_string_lossy())
    {
        return Err(MediaError::InvalidInput(
            "output must not overwrite source".into(),
        ));
    }
    Ok(())
}

pub struct FfmpegFrameSource {
    path: PathBuf,
    ffmpeg: PathBuf,
    width: u32,
    height: u32,
    hwaccel: Option<String>,
    decoded_any: bool,
    closed: bool,
    timeout: Duration,
    last_diagnostic: String,
    verbose: bool,
}
impl FfmpegFrameSource {
    pub fn open(
        path: &Path,
        tools: &FfmpegTools,
        hwaccel: Option<&str>,
    ) -> Result<Self, MediaError> {
        let (width, height) = tools.dimensions(path)?;
        Ok(Self {
            path: path.into(),
            ffmpeg: tools.ffmpeg.clone(),
            width,
            height,
            hwaccel: hwaccel.map(str::to_owned),
            decoded_any: false,
            closed: false,
            timeout: Duration::from_secs(60),
            last_diagnostic: String::new(),
            verbose: tools.verbose,
        })
    }
    pub fn width(&self) -> u32 {
        self.width
    }
    pub fn height(&self) -> u32 {
        self.height
    }
    pub fn is_open(&self) -> bool {
        !self.closed
    }
    pub fn close(&mut self) {
        self.closed = true;
    }
    pub fn set_decode_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }
    pub fn last_diagnostic(&self) -> &str {
        &self.last_diagnostic
    }
    pub fn hwaccel(&self) -> Option<&str> {
        self.hwaccel.as_deref()
    }
    pub fn read_at(&mut self, sec: f64) -> Result<Option<BgrFrame>, MediaError> {
        if self.closed {
            return Ok(None);
        }
        if !sec.is_finite() {
            return Err(MediaError::InvalidInput("seek time must be finite".into()));
        }
        let frame = self.decode(sec)?;
        if frame.is_some() {
            self.decoded_any = true;
            return Ok(frame);
        }
        if self.decoded_any || self.decode(0.0)?.is_some() {
            self.decoded_any = true;
            return Ok(None);
        }
        Err(MediaError::VideoUnreadable(format!(
            "ffmpeg cannot decode any frame from {}: {}",
            self.path.display(),
            self.last_diagnostic
        )))
    }
    fn decode(&mut self, sec: f64) -> Result<Option<BgrFrame>, MediaError> {
        let hardware = self.hwaccel.clone();
        let frame = self.grab(sec, hardware.as_deref())?;
        if frame.is_none() && hardware.is_some() {
            self.hwaccel = None;
            return self.grab(sec, None);
        }
        Ok(frame)
    }
    fn grab(&mut self, sec: f64, hwaccel: Option<&str>) -> Result<Option<BgrFrame>, MediaError> {
        let mut command = Command::new(&self.ffmpeg);
        command.args(["-hide_banner", "-loglevel", "error"]);
        if let Some(hw) = hwaccel {
            command.args(["-hwaccel", hw]);
        }
        command
            .args(["-ss", &format!("{:.3}", sec.max(0.0)), "-i"])
            .arg(&self.path)
            .args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "bgr24", "-"]);
        let output = match run(&mut command, self.timeout, self.verbose) {
            Ok(output) => output,
            Err(e @ MediaError::Timeout(_)) => {
                self.last_diagnostic = e.to_string();
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        self.last_diagnostic =
            String::from_utf8_lossy(&output.stderr[output.stderr.len().saturating_sub(400)..])
                .trim()
                .into();
        if !output.status.success() {
            return Ok(None);
        }
        Ok(BgrFrame::new(self.width, self.height, output.stdout).ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static TEST_COUNTER: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(label: &str) -> Self {
            let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "pubg-media-test-{label}-{}-{id}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_fake_tool(dir: &Path, filename: &str, body: &str) -> PathBuf {
        let path = dir.join(filename);
        fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn explicit_path_rejects_missing_and_directory() {
        let dir = TempDir::new("explicit");
        let missing = dir.path().join("does-not-exist.exe");
        let err = find_binary("ffmpeg.exe", Some(&missing)).unwrap_err();
        assert!(
            matches!(err, MediaError::InvalidInput(_)),
            "expected InvalidInput, got {err:?}"
        );
        assert!(
            err.to_string().contains("does not exist"),
            "unexpected error: {err}"
        );

        let err = find_binary("ffmpeg.exe", Some(dir.path())).unwrap_err();
        assert!(
            matches!(err, MediaError::InvalidInput(_)),
            "expected InvalidInput for directory, got {err:?}"
        );
        assert!(
            err.to_string().contains("is not a file"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn discovery_does_not_hijack_from_cwd() {
        struct CwdGuard(PathBuf);
        impl Drop for CwdGuard {
            fn drop(&mut self) {
                let _ = std::env::set_current_dir(&self.0);
            }
        }
        let dir = TempDir::new("cwd-hijack");
        let direct = dir.path().join("ffmpeg.exe");
        fs::write(&direct, b"fake").unwrap();
        let vendor = dir.path().join("vendor/ffmpeg");
        fs::create_dir_all(&vendor).unwrap();
        let vendored = vendor.join("ffmpeg.exe");
        fs::write(&vendored, b"fake").unwrap();

        let original_cwd = std::env::current_dir().unwrap();
        let _guard = CwdGuard(original_cwd);
        std::env::set_current_dir(dir.path()).unwrap();

        // Without explicit path, discovery must never return a binary from cwd.
        if let Ok(found) = find_binary("ffmpeg.exe", None) {
            assert!(
                !found.starts_with(dir.path()),
                "find_binary hijacked binary from cwd: {}",
                found.display()
            );
        }

        // Explicit path still works for files inside cwd.
        let explicit = find_binary("ffmpeg.exe", Some(&direct)).unwrap();
        assert_eq!(explicit, direct);
    }

    #[test]
    fn parses_and_validates_ffmpeg_version_tokens() {
        assert_eq!(
            ParsedFfmpegVersion::parse("7.1.1-essentials_build-www.gyan.dev"),
            Some(ParsedFfmpegVersion::Release { major: 7, minor: 1 })
        );
        assert_eq!(
            ParsedFfmpegVersion::parse("n7.1-12-gabcdef"),
            Some(ParsedFfmpegVersion::Release { major: 7, minor: 1 })
        );
        assert_eq!(
            ParsedFfmpegVersion::parse("N-127021-ge0c94b2d1c-20260930"),
            Some(ParsedFfmpegVersion::GitRev(127021))
        );
        assert_eq!(
            ParsedFfmpegVersion::parse("2026-09-30-git-abcdef1234-essentials_build"),
            Some(ParsedFfmpegVersion::GitDate {
                year: 2026,
                month: 9,
                day: 30
            })
        );
        assert_eq!(ParsedFfmpegVersion::parse("garbage"), None);

        assert!(ParsedFfmpegVersion::Release { major: 4, minor: 4 }.meets_minimum());
        assert!(!ParsedFfmpegVersion::Release { major: 4, minor: 3 }.meets_minimum());
        assert!(ParsedFfmpegVersion::GitRev(127021).meets_minimum());
        assert!(!ParsedFfmpegVersion::GitRev(90000).meets_minimum());
        assert!(ParsedFfmpegVersion::GitDate {
            year: 2021,
            month: 1,
            day: 1
        }
        .meets_minimum());
        assert!(!ParsedFfmpegVersion::GitDate {
            year: 2020,
            month: 12,
            day: 31
        }
        .meets_minimum());
    }

    #[cfg(windows)]
    #[test]
    fn discover_validates_version_minimum_and_consistency() {
        let dir = TempDir::new("versions");

        // Matching release versions (same major) succeed.
        let ff_71 = write_fake_tool(
            dir.path(),
            "ffmpeg_71.cmd",
            "@echo off\r\necho ffmpeg version 7.1.1-essentials_build Copyright (c) 2000-2025\r\n",
        );
        let fp_70 = write_fake_tool(
            dir.path(),
            "ffprobe_70.cmd",
            "@echo off\r\necho ffprobe version 7.0.2-essentials_build Copyright (c) 2000-2025\r\n",
        );
        assert!(FfmpegTools::discover(Some(&ff_71), Some(&fp_70)).is_ok());

        // Matching BtbN nightly git rev succeeds.
        let ff_git = write_fake_tool(
            dir.path(),
            "ffmpeg_git.cmd",
            "@echo off\r\necho ffmpeg version N-127021-ge0c94b2d1c-20260930 Copyright (c) 2000-2026\r\n",
        );
        let fp_git = write_fake_tool(
            dir.path(),
            "ffprobe_git.cmd",
            "@echo off\r\necho ffprobe version N-127021-ge0c94b2d1c-20260930 Copyright (c) 2000-2026\r\n",
        );
        assert!(FfmpegTools::discover(Some(&ff_git), Some(&fp_git)).is_ok());

        // Mismatched major versions fail with a readable error.
        let fp_61 = write_fake_tool(
            dir.path(),
            "ffprobe_61.cmd",
            "@echo off\r\necho ffprobe version 6.1.1 Copyright (c) 2000-2024\r\n",
        );
        let err = FfmpegTools::discover(Some(&ff_71), Some(&fp_61)).unwrap_err();
        assert!(
            matches!(err, MediaError::RuntimeUnavailable(_)),
            "expected RuntimeUnavailable, got {err:?}"
        );
        assert!(
            err.to_string().contains("do not match"),
            "unexpected error: {err}"
        );

        // Mismatched release vs git build fails.
        let err = FfmpegTools::discover(Some(&ff_71), Some(&fp_git)).unwrap_err();
        assert!(
            err.to_string().contains("do not match"),
            "unexpected error: {err}"
        );

        // Too-old version fails with a readable error.
        let ff_old = write_fake_tool(
            dir.path(),
            "ffmpeg_old.cmd",
            "@echo off\r\necho ffmpeg version 4.3.2 Copyright (c) 2000-2021\r\n",
        );
        let fp_old = write_fake_tool(
            dir.path(),
            "ffprobe_old.cmd",
            "@echo off\r\necho ffprobe version 4.3.2 Copyright (c) 2000-2021\r\n",
        );
        let err = FfmpegTools::discover(Some(&ff_old), Some(&fp_old)).unwrap_err();
        assert!(
            matches!(err, MediaError::RuntimeUnavailable(_)),
            "expected RuntimeUnavailable, got {err:?}"
        );
        assert!(
            err.to_string().contains("is too old"),
            "unexpected error: {err}"
        );

        // Unparseable version output fails.
        let ff_bad = write_fake_tool(
            dir.path(),
            "ffmpeg_bad.cmd",
            "@echo off\r\necho not ffmpeg output\r\n",
        );
        let err = FfmpegTools::discover(Some(&ff_bad), Some(&fp_70)).unwrap_err();
        assert!(
            err.to_string().contains("Could not parse ffmpeg version"),
            "unexpected error: {err}"
        );

        // Non-zero exit code fails.
        let ff_fail = write_fake_tool(
            dir.path(),
            "ffmpeg_fail.cmd",
            "@echo off\r\necho broken 1>&2\r\nexit /b 1\r\n",
        );
        let err = FfmpegTools::discover(Some(&ff_fail), Some(&fp_70)).unwrap_err();
        assert!(
            err.to_string().contains("Failed to execute ffmpeg"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn parse_merged_probe_output_extracts_codec_dimensions_and_duration() {
        let path = Path::new("clip.mp4");
        let parsed = parse_merged_probe_output(
            "codec_name=h264\r\nwidth=1920\r\nheight=1080\r\nduration=62.500000\r\n",
            path,
        )
        .unwrap();
        assert_eq!(
            parsed,
            SourceMetadata {
                width: 1920,
                height: 1080,
                duration: 62.5,
                codec_name: Some("h264".into()),
            }
        );

        // Missing or N/A codec_name is allowed and yields None.
        let no_codec = parse_merged_probe_output(
            "codec_name=N/A\nwidth=1280\nheight=720\nduration=0.0\n",
            path,
        )
        .unwrap();
        assert_eq!(no_codec.codec_name, None);
        assert_eq!(no_codec.width, 1280);
        assert_eq!(no_codec.height, 720);
        assert_eq!(no_codec.duration, 0.0);

        // Missing dimensions fails with VideoUnreadable.
        let missing_dims = parse_merged_probe_output(
            "codec_name=hevc\nwidth=0\nheight=1080\nduration=10.0\n",
            path,
        )
        .unwrap_err();
        assert!(matches!(missing_dims, MediaError::VideoUnreadable(_)));
        assert!(missing_dims.to_string().contains("invalid dimensions"));

        // Missing or invalid duration fails with VideoUnreadable.
        let bad_duration = parse_merged_probe_output(
            "codec_name=hevc\nwidth=1920\nheight=1080\nduration=N/A\n",
            path,
        )
        .unwrap_err();
        assert!(matches!(bad_duration, MediaError::VideoUnreadable(_)));
        assert!(bad_duration.to_string().contains("invalid duration"));

        let neg_duration = parse_merged_probe_output(
            "codec_name=hevc\nwidth=1920\nheight=1080\nduration=-1.5\n",
            path,
        )
        .unwrap_err();
        assert!(matches!(neg_duration, MediaError::VideoUnreadable(_)));
    }

    #[test]
    fn yuv_output_color_options_strips_rgb_and_gbr_colorspace() {
        let gbr = SourceVideoFormat {
            color_options: vec![
                "-color_range".into(),
                "pc".into(),
                "-colorspace".into(),
                "gbr".into(),
                "-color_primaries".into(),
                "bt709".into(),
            ],
            ..Default::default()
        };
        assert_eq!(
            gbr.yuv_output_color_options(),
            vec!["-color_range", "pc", "-color_primaries", "bt709"]
        );

        let rgb = SourceVideoFormat {
            color_options: vec!["-colorspace".into(), "rgb".into()],
            ..Default::default()
        };
        assert!(rgb.yuv_output_color_options().is_empty());

        let yuv = SourceVideoFormat {
            color_options: vec![
                "-colorspace".into(),
                "bt709".into(),
                "-color_range".into(),
                "tv".into(),
            ],
            ..Default::default()
        };
        assert_eq!(
            yuv.yuv_output_color_options(),
            vec!["-colorspace", "bt709", "-color_range", "tv"]
        );
    }

    #[test]
    fn trim_clip_handles_rgb_gbr_source_with_libx264() {
        let Ok(tools) = FfmpegTools::discover(None, None) else {
            return;
        };
        let dir = TempDir::new("gbr-trim");
        let src = dir.path().join("rgb_source.mp4");
        let out = dir.path().join("trimmed.mp4");
        checked(
            Command::new(&tools.ffmpeg)
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    "color=red:s=64x48:r=10:d=1",
                    "-c:v",
                    "libx264rgb",
                    "-crf",
                    "0",
                    "-preset",
                    "ultrafast",
                ])
                .arg(&src),
            Duration::from_secs(30),
            false,
        )
        .unwrap();

        let format = tools.source_video_format(&src).unwrap();
        assert!(
            format
                .color_options
                .chunks_exact(2)
                .any(|pair| pair[0] == "-colorspace" && pair[1] == "gbr"),
            "expected libx264rgb fixture to report color_space=gbr, got {:?}",
            format.color_options
        );

        let codec = tools
            .trim_clip_with_encoder(&src, &out, 0.0, 0.5, false, false)
            .unwrap();
        assert_eq!(codec, "libx264");
        assert!(out.is_file());
    }
}
