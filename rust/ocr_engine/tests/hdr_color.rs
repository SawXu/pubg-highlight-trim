use pubg_ocr_engine::media::FfmpegTools;
use std::process::Command;

fn checked(command: &mut Command) -> Vec<u8> {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

// ST 2084 EOTF inverse, with absolute luminance in cd/m² (ITU-R BT.2100).
fn pq(nits: f64) -> u16 {
    let p = (nits / 10_000.).powf(2610. / 16384.);
    (((3424. / 4096. + 2413. / 128. * p) / (1. + 2392. / 128. * p)).powf(2523. / 32.) * 65535.)
        .round() as u16
}

#[test]
fn pq_absolute_luminance_and_bright_color_survive_sdr_mapping() {
    let tools = FfmpegTools::discover(None, None).unwrap();
    let dir = std::env::temp_dir().join(format!("pubg-pq-color-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // Each flat patch is large enough to measure away from chroma/codec boundaries.
    let patches = [
        [0., 0., 0.],
        [10., 10., 10.],
        [100., 100., 100.],
        [203., 203., 203.],
        [1000., 1000., 1000.],
        [10000., 10000., 10000.],
        [400., 100., 50.],
        [50., 400., 100.],
    ];
    let (w, h) = (patches.len() * 32, 32);
    let mut bytes = Vec::new();
    for channel in [1, 2, 0] {
        for _ in 0..h {
            for patch in patches {
                for _ in 0..32 {
                    bytes.extend_from_slice(&pq(patch[channel]).to_le_bytes());
                }
            }
        }
    }
    let raw = dir.join("patches.gbr");
    std::fs::write(&raw, bytes).unwrap();
    for wide in [false, true] {
        let (prim, matrix, range, tag) = if wide {
            ("bt2020", "bt2020nc", "full", "pc")
        } else {
            ("bt709", "bt709", "limited", "tv")
        };
        let src = dir.join("pq.mp4");
        checked(Command::new(&tools.ffmpeg).args(["-v","error","-y","-f","rawvideo","-pixel_format","gbrp16le","-video_size",&format!("{w}x{h}"),"-framerate","1","-i"])
        .arg(&raw).args(["-vf",&format!("zscale=pin={prim}:tin=smpte2084:min=gbr:rin=full:p={prim}:t=smpte2084:m={matrix}:r={range},format=yuv444p10le"),"-frames:v","1","-c:v","libx265","-preset","ultrafast","-x265-params","lossless=1:log-level=error","-color_primaries",prim,"-color_trc","smpte2084","-colorspace",matrix,"-color_range",tag]).arg(&src));
        let out = dir.join("sdr.mp4");
        tools.trim_clip(&src, &out, 0., 1.).unwrap();
        let decoded=checked(Command::new(&tools.ffmpeg).args(["-v","error","-i"]).arg(&out)
        .args(["-vf","zscale=pin=bt709:tin=bt709:min=bt709:rin=limited:t=linear:m=gbr:r=full,format=gbrpf32le","-frames:v","1","-f","rawvideo","-"]));
        let plane = w * h;
        let sample = |patch: usize| -> [f64; 3] {
            [2, 0, 1].map(|channel| {
                let i = (channel * plane + 16 * w + patch * 32 + 16) * 4;
                f32::from_le_bytes(decoded[i..i + 4].try_into().unwrap()) as f64
            })
        };
        let values: Vec<_> = (0..patches.len()).map(sample).collect();
        eprintln!("mapped linear RGB: {values:?}");
        // Independent filmic curve math. 10000 nit PQ peak maps to SDR white;
        // ordinary 100/203 nit surfaces retain headroom rather than becoming near-white.
        let hable =
            |x: f64| (x * (0.15 * x + 0.05) + 0.004) / (x * (0.15 * x + 0.5) + 0.06) - 0.02 / 0.3;
        for (i, nits) in [0., 10., 100., 203., 1000., 10000.].into_iter().enumerate() {
            let expected = hable(nits / 100.) / hable(100.);
            for channel in values[i] {
                assert!(
                    (channel - expected).abs() < 0.035,
                    "patch {nits} nit: {channel} vs {expected}"
                );
            }
        }
        // In-gamut bright colors must not be mixed towards gray above 200 nit.
        for i in [6, 7] {
            let [r, g, b] = patches[i];
            // Linear BT.2020 to BT.709, including negative out-of-gamut components.
            let rgb = if wide {
                [
                    1.66049 * r - 0.58764 * g - 0.07285 * b,
                    -0.12455 * r + 1.1329 * g - 0.00835 * b,
                    -0.01815 * r - 0.10058 * g + 1.11873 * b,
                ]
            } else {
                patches[i]
            };
            let peak = rgb.into_iter().fold(0.0_f64, f64::max);
            let expected_max = hable(peak / 100.) / hable(100.);
            for c in 0..3 {
                let expected = rgb[c].max(0.) / peak * expected_max;
                assert!(
                    (values[i][c] - expected).abs() < 0.035,
                    "bright color {i} channel {c}: {:?}",
                    values[i]
                );
            }
        }
        std::fs::remove_file(out).unwrap();
    }
    std::fs::remove_dir_all(dir).unwrap();
}
