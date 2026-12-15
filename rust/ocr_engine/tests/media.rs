use pubg_ocr_engine::media::{FfmpegFrameSource, FfmpegTools};
use std::{path::PathBuf, process::Command};

fn tools() -> FfmpegTools {
    match FfmpegTools::discover(None, None) {
        Ok(tools) => tools,
        Err(error) => {
            // Linked worktrees intentionally do not duplicate untracked vendor
            // binaries. Reuse the primary checkout's bundle for tests only;
            // application discovery must never depend on Git being installed.
            if std::env::var_os("PUBG_HIGHLIGHT_TRIM_FFMPEG_DIR").is_none() {
                if let Ok(output) = Command::new("git")
                    .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
                    .current_dir(env!("CARGO_MANIFEST_DIR"))
                    .output()
                {
                    if output.status.success() {
                        let common = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
                        if common.file_name().is_some_and(|name| name == ".git") {
                            if let Some(root) = common.parent() {
                                let dir = root.join("vendor/ffmpeg");
                                if let Ok(tools) = FfmpegTools::discover(
                                    Some(&dir.join("ffmpeg.exe")),
                                    Some(&dir.join("ffprobe.exe")),
                                ) {
                                    return tools;
                                }
                            }
                        }
                    }
                }
            }
            panic!("Media integration tests require real FFmpeg/FFprobe (not OCR models). Run scripts/download_ffmpeg.ps1 or set PUBG_HIGHLIGHT_TRIM_FFMPEG_DIR. No media checks were skipped: {error}");
        }
    }
}
#[test]
fn pq_and_hlg_tone_map_pixels_and_remove_hdr_metadata_with_compatible_sdr_merge() {
    let tools = tools();
    let dir = std::env::temp_dir().join(format!("pubg-tone-map-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut mapped = vec![];
    let mut hdr = vec![];
    for transfer in ["smpte2084", "arib-std-b67"] {
        let src = dir.join(format!("{transfer}.mp4"));
        let output = Command::new(&tools.ffmpeg).args([
            "-v", "error", "-y", "-f", "lavfi", "-i",
            "nullsrc=s=256x64:r=10,format=yuv420p10le,geq=lum='64+876*X/255':cb=512:cr=512",
            "-vf", &format!("setparams=color_primaries=bt2020:color_trc={transfer}:colorspace=bt2020nc:range=limited"),
            "-t", "0.5", "-c:v", "libx265", "-preset", "ultrafast", "-x265-params",
            "log-level=error:master-display=G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)L(10000000,1):max-cll=1000,400",
            "-color_primaries", "bt2020", "-color_trc", transfer, "-colorspace", "bt2020nc", "-color_range", "tv",
        ]).arg(&src).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let source_probe = Command::new(&tools.ffprobe)
            .args([
                "-v",
                "error",
                "-show_streams",
                "-show_frames",
                "-of",
                "json",
            ])
            .arg(&src)
            .output()
            .unwrap();
        assert!(source_probe.status.success());
        let source_info: serde_json::Value = serde_json::from_slice(&source_probe.stdout).unwrap();
        assert_eq!(source_info["streams"][0]["color_transfer"], transfer);
        assert!(source_info.to_string().contains("Mastering display"));
        assert!(source_info.to_string().contains("Content light"));
        let out = dir.join(format!("{transfer}-sdr.mp4"));
        let codec = tools.trim_clip(&src, &out, 0., 0.5).unwrap();
        assert!(["h264_nvenc", "libx264"].contains(&codec));
        let info = Command::new(&tools.ffprobe)
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_streams",
                "-show_frames",
                "-of",
                "json",
            ])
            .arg(&out)
            .output()
            .unwrap();
        assert!(info.status.success());
        let info: serde_json::Value = serde_json::from_slice(&info.stdout).unwrap();
        for (key, expected) in [
            ("codec_name", "h264"),
            ("pix_fmt", "yuv420p"),
            ("color_transfer", "bt709"),
            ("color_primaries", "bt709"),
            ("color_space", "bt709"),
            ("color_range", "tv"),
        ] {
            assert_eq!(info["streams"][0][key], expected, "{info}");
        }
        let json = info.to_string();
        for forbidden in [
            "smpte2084",
            "arib-std-b67",
            "bt2020",
            "Mastering display",
            "Content light",
        ] {
            assert!(!json.contains(forbidden), "HDR metadata leaked: {json}");
        }
        let pixels = |path: &std::path::Path| {
            let result = Command::new(&tools.ffmpeg)
                .args(["-v", "error", "-i"])
                .arg(path)
                .args(["-frames:v", "1", "-pix_fmt", "gray", "-f", "rawvideo", "-"])
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            assert_eq!(result.stdout.len(), 256 * 64);
            result.stdout
        };
        let source_pixels = pixels(&src);
        let sdr_pixels = pixels(&out);
        let row = &sdr_pixels[32 * 256..33 * 256];
        assert!(
            row[0] < 10 && row[255] > 240,
            "black/white endpoints: {} {}",
            row[0],
            row[255]
        );
        // A tag-only conversion would keep this encoded ramp essentially unchanged.
        let mean_difference = source_pixels
            .iter()
            .zip(&sdr_pixels)
            .map(|(a, b)| (*a as f64 - *b as f64).abs())
            .sum::<f64>()
            / sdr_pixels.len() as f64;
        if transfer == "smpte2084" {
            assert!(
                mean_difference > 10.,
                "not a real PQ tone map: {mean_difference}"
            );
        } else {
            // Hable on HLG is close to the encoded ramp overall. Check the
            // opposite midtone and highlight shifts, averaging codec noise.
            let shift = |start: usize| {
                (start..start + 24)
                    .map(|x| row[x] as f64 - source_pixels[32 * 256 + x] as f64)
                    .sum::<f64>()
                    / 24.
            };
            assert!(
                shift(136) < -2. && shift(208) > 2.,
                "HLG shifts: {} {}",
                shift(136),
                shift(208)
            );
        }
        for x in (16..256).step_by(16) {
            assert!(
                row[x] as i16 >= row[x - 16] as i16 - 3,
                "non-monotonic luminance: {row:?}"
            );
        }
        let preserved = dir.join(format!("{transfer}-preserved.mp4"));
        pubg_ocr_engine::media::TrimEncoder::new(&tools)
            .with_preserve_hdr(true)
            .trim_clip(&src, &preserved, 0., 0.5)
            .unwrap();
        let invalid_merge = dir.join("invalid.mp4");
        assert!(tools
            .concat_clips(&[out.clone(), preserved.clone()], &invalid_merge)
            .is_err());
        hdr.push(preserved);
        assert!(!invalid_merge.exists());
        mapped.push(out);
    }
    // Even matching HEVC Main10 clips cannot stream-copy PQ and HLG together.
    assert!(tools
        .concat_clips(&hdr, &dir.join("mixed-hdr.mp4"))
        .is_err());
    // A normal SDR source remains compatible with both normalized HDR variants.
    let sdr_src = dir.join("sdr.mp4");
    assert!(Command::new(&tools.ffmpeg)
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "color=gray:s=256x64:r=10",
            "-t",
            "0.5",
            "-c:v",
            "libx264"
        ])
        .arg(&sdr_src)
        .status()
        .unwrap()
        .success());
    let sdr = dir.join("sdr-trim.mp4");
    tools.trim_clip(&sdr_src, &sdr, 0., 0.5).unwrap();
    mapped.push(sdr);
    let merged = dir.join("merged.mp4");
    tools.concat_clips(&mapped, &merged).unwrap();
    let decode = Command::new(&tools.ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(&merged)
        .args(["-f", "null", "-"])
        .output()
        .unwrap();
    assert!(
        decode.status.success() && decode.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&decode.stderr)
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn hdr_main10_clips_keep_hvc1_and_color_metadata_after_concat() {
    let tools = tools();
    let dir = std::env::temp_dir().join(format!("pubg-hdr-concat-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("source.mp4");
    assert!(Command::new(&tools.ffmpeg).args([
        "-v", "error", "-y", "-f", "lavfi", "-i", "color=red:size=64x48:rate=10",
        "-t", "1", "-c:v", "libx265", "-preset", "ultrafast", "-x265-params", "log-level=error",
        "-pix_fmt", "yuv420p10le", "-vf", "setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc:range=limited",
        "-color_primaries", "bt2020", "-color_trc", "smpte2084",
        "-colorspace", "bt2020nc", "-color_range", "tv",
    ]).arg(&src).status().unwrap().success());
    let one = dir.join("one.mp4");
    let two = dir.join("two.mp4");
    for out in [&one, &two] {
        let codec = pubg_ocr_engine::media::TrimEncoder::new(&tools)
            .with_preserve_hdr(true)
            .trim_clip(&src, out, 0., 0.5)
            .unwrap();
        assert!(["hevc_nvenc", "libx265"].contains(&codec));
    }
    let merged = dir.join("merged.mp4");
    tools
        .concat_clips(&[one.clone(), two.clone()], &merged)
        .unwrap();
    for out in [&one, &two, &merged] {
        let probe = Command::new(&tools.ffprobe).args([
            "-v", "error", "-select_streams", "v:0", "-show_entries",
            "stream=codec_name,codec_tag_string,profile,pix_fmt,color_primaries,color_transfer,color_space,color_range",
            "-of", "json",
        ]).arg(out).output().unwrap();
        assert!(probe.status.success());
        let info: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
        let video = &info["streams"][0];
        for (key, expected) in [
            ("codec_name", "hevc"),
            ("codec_tag_string", "hvc1"),
            ("profile", "Main 10"),
            ("pix_fmt", "yuv420p10le"),
            ("color_primaries", "bt2020"),
            ("color_transfer", "smpte2084"),
            ("color_space", "bt2020nc"),
            ("color_range", "tv"),
        ] {
            assert_eq!(video[key], expected, "{out:?}: {info}");
        }
        let decode = Command::new(&tools.ffmpeg)
            .args(["-v", "error", "-i"])
            .arg(out)
            .args(["-f", "null", "-"])
            .output()
            .unwrap();
        assert!(
            decode.status.success(),
            "{}",
            String::from_utf8_lossy(&decode.stderr)
        );
        assert!(
            decode.stderr.is_empty(),
            "{}",
            String::from_utf8_lossy(&decode.stderr)
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn ten_bit_sdr_retains_main10_without_tone_mapping() {
    let tools = tools();
    let dir = std::env::temp_dir().join(format!("pubg-ten-bit-sdr-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let source = dir.join("source.mp4");
    assert!(Command::new(&tools.ffmpeg).args([
        "-v", "error", "-y", "-f", "lavfi", "-i", "color=gray:s=64x48:r=10", "-t", "0.5",
        "-vf", "format=yuv420p10le,setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709:range=limited",
        "-c:v", "libx265", "-preset", "ultrafast", "-x265-params", "log-level=error"
    ]).arg(&source).status().unwrap().success());
    let out = dir.join("out.mp4");
    let codec = tools.trim_clip(&source, &out, 0., 0.5).unwrap();
    assert!(["hevc_nvenc", "libx265"].contains(&codec));
    let probe = Command::new(&tools.ffprobe)
        .args(["-v", "error", "-show_streams", "-of", "json"])
        .arg(&out)
        .output()
        .unwrap();
    assert!(probe.status.success());
    let info: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
    assert_eq!(info["streams"][0]["profile"], "Main 10");
    assert_eq!(info["streams"][0]["pix_fmt"], "yuv420p10le");
    assert_eq!(info["streams"][0]["color_transfer"], "bt709");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn seek_outside_video_is_not_an_unreadable_video() {
    let tools = tools();
    let dir = std::env::temp_dir().join(format!("pubg-media-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("合成 clip.mp4");
    let status = Command::new(&tools.ffmpeg)
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "color=red:size=32x24:rate=10",
            "-t",
            "1",
            "-c:v",
            "libx264",
        ])
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(tools.source_codec(&path).as_deref(), Some("h264"));
    let version = tools.version_token().expect("real ffmpeg version token");
    assert!(!version.contains(['/', '\\', ' ']));
    assert_eq!(tools.source_codec(&dir.join("missing.mp4")), None);
    let mut source = FfmpegFrameSource::open(&path, &tools, None).unwrap();
    assert_eq!((source.width(), source.height()), (32, 24));
    assert!(source.read_at(99.0).unwrap().is_none());
    let frame = source.read_at(0.2).unwrap().unwrap();
    assert!(frame.pixels()[2] > 240 && frame.pixels()[0] < 10);
    assert_eq!(source.hwaccel(), None); // software is the default.
    let mut hardware =
        FfmpegFrameSource::open(&path, &tools, Some("not_a_real_accelerator")).unwrap();
    assert_eq!(hardware.read_at(0.2).unwrap().unwrap(), frame);
    assert_eq!(hardware.hwaccel(), None); // first failure permanently disables hardware.
    assert_eq!(hardware.read_at(0.2).unwrap().unwrap(), frame);
    let mut timed_out = FfmpegFrameSource::open(&path, &tools, None).unwrap();
    timed_out.set_decode_timeout(std::time::Duration::ZERO);
    assert!(timed_out.read_at(0.0).is_err());
    assert!(timed_out.last_diagnostic().contains("timed out"));
    timed_out.set_decode_timeout(std::time::Duration::from_secs(60));
    assert_eq!(timed_out.read_at(0.2).unwrap().unwrap(), frame);
    // A later bad read must not retroactively mark the whole source unreadable.
    source.set_decode_timeout(std::time::Duration::ZERO);
    assert!(source.read_at(0.3).unwrap().is_none());
    source.close();
    assert!(!source.is_open());
    assert!(source.read_at(0.0).unwrap().is_none());
    let mut never_decoded = FfmpegFrameSource::open(&path, &tools, None).unwrap();
    std::fs::write(&path, b"not decodable anymore").unwrap();
    assert!(matches!(
        never_decoded.read_at(0.0),
        Err(pubg_ocr_engine::media::MediaError::VideoUnreadable(_))
    ));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn bad_container_is_an_error_not_a_clean_empty_result() {
    let tools = tools();
    assert!(FfmpegFrameSource::open(&PathBuf::from("missing.mp4"), &tools, None).is_err());
    assert!(FfmpegTools::discover(Some(std::path::Path::new("missing-ffmpeg.exe")), None).is_err());
}

#[test]
fn av1_software_seek_and_explicit_hardware_failure_have_identical_pixels() {
    let tools = tools();
    let dir = std::env::temp_dir().join(format!("pubg-av1-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("av1.mp4");
    assert!(Command::new(&tools.ffmpeg)
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=64x48:rate=10",
            "-t",
            "1",
            "-c:v",
            "libaom-av1",
            "-cpu-used",
            "8",
            "-crf",
            "40"
        ])
        .arg(&path)
        .status()
        .unwrap()
        .success());
    let mut software = FfmpegFrameSource::open(&path, &tools, None).unwrap();
    let mut fallback = FfmpegFrameSource::open(&path, &tools, Some("invalid_hwaccel")).unwrap();
    for sec in [0.6, 0.1, 0.8] {
        assert_eq!(
            software.read_at(sec).unwrap().unwrap(),
            fallback.read_at(sec).unwrap().unwrap()
        );
    }
    assert_eq!(fallback.hwaccel(), None);
    std::fs::remove_dir_all(dir).unwrap();
}
#[test]
fn synthesized_av1_seek_latency_stays_within_historical_h264_smoke_bound() {
    let tools = tools();
    let dir = std::env::temp_dir().join(format!("pubg-seek-latency-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let av1 = dir.join("av1.mp4");
    let h264 = dir.join("h264.mp4");
    for (path, codec) in [
        (
            &av1,
            vec!["-c:v", "libaom-av1", "-cpu-used", "8", "-crf", "40"],
        ),
        (&h264, vec!["-c:v", "libx264"]),
    ] {
        assert!(Command::new(&tools.ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=2:size=320x240:rate=30",
                "-pix_fmt",
                "yuv420p"
            ])
            .args(codec)
            .arg(path)
            .status()
            .unwrap()
            .success());
    }
    let median = |path: &std::path::Path| {
        let mut source = FfmpegFrameSource::open(path, &tools, None).unwrap();
        let mut latencies = Vec::new();
        for sec in [0.2, 0.8, 1.4, 0.5, 1.0] {
            let start = std::time::Instant::now();
            assert!(source.read_at(sec).unwrap().is_some());
            latencies.push(start.elapsed().as_secs_f64());
        }
        latencies.sort_by(f64::total_cmp);
        latencies[latencies.len() / 2]
    };
    let av1_median = median(&av1);
    let h264_median = median(&h264);
    // Preserves the old synthetic smoke limit, not a new full-corpus performance approval.
    assert!(
        av1_median <= h264_median * 4.0,
        "AV1 median {av1_median}s > 4 * H264 median {h264_median}s"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn trim_and_merge_encode_only_the_supplied_event_windows() {
    let tools = tools();
    let dir = std::env::temp_dir().join(format!("pubg-trim-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("source.mp4");
    assert!(Command::new(&tools.ffmpeg)
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "color=red:size=64x48:rate=20:duration=2[r];color=blue:size=64x48:rate=20:duration=2[b];[r][b]concat=n=2:v=1:a=0",
            "-t",
            "4",
            "-c:v",
            "libx264"
        ])
        .arg(&src)
        .status()
        .unwrap()
        .success());
    let original = std::fs::read(&src).unwrap();
    let one = dir.join("一' clip.mp4");
    let two = dir.join("two.mp4");
    let merged = dir.join("merged.mp4");
    let mut encoder = pubg_ocr_engine::media::TrimEncoder::new(&tools);
    let codec = encoder.trim_clip(&src, &one, 0.5, 0.75).unwrap();
    assert!(["available", "unavailable"].contains(&encoder.diagnostics().capability));
    assert!(encoder.diagnostics().probe_seconds > 0.0);
    assert!(["libx264", "h264_nvenc"].contains(&codec));
    encoder.trim_clip(&src, &two, 2.0, 0.5).unwrap();
    assert!((tools.duration_sec(&one).unwrap() - 0.75).abs() < 0.06);
    assert!((tools.duration_sec(&two).unwrap() - 0.5).abs() < 0.06);
    let list = tools
        .concat_clips(&[one.clone(), two.clone()], &merged)
        .unwrap();
    assert!(list.exists());
    assert!((tools.probe(&merged).unwrap().duration - 1.25).abs() < 0.1);
    let mut source = FfmpegFrameSource::open(&merged, &tools, None).unwrap();
    let first = source.read_at(0.0).unwrap().unwrap();
    assert!(
        first.pixels()[2] > 240 && first.pixels()[0] < 10,
        "first window must come from red half"
    );
    let second = source.read_at(1.0).unwrap().unwrap();
    assert!(
        second.pixels()[0] > 240 && second.pixels()[2] < 10,
        "second window must come from blue half, not beginning of source"
    );
    assert!(tools.trim_clip(&src, &src, 0., 1.).is_err());
    let alias = dir.join("hardlink.mp4");
    std::fs::hard_link(&src, &alias).unwrap();
    assert!(tools.trim_clip(&src, &alias, 0., 1.).is_err());
    assert!(tools.concat_clips(&[src.clone()], &src).is_err());
    assert!(tools.trim_clip(&src, &one, 0., f64::NAN).is_err());
    assert_eq!(std::fs::read(&src).unwrap(), original);
    std::fs::remove_dir_all(dir).unwrap();
}
