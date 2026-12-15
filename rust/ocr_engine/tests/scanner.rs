use pubg_ocr_engine::events::{default_language_profile, language_profile};
use pubg_ocr_engine::scanner::{
    detect_events, FrameRead, GateResult, Health, OcrConfig, Recognition, ScanBackend,
};
use serde::Deserialize;

#[derive(Default)]
struct RecordingBackend {
    recognized: Vec<f64>,
    panels: Vec<f64>,
    states: Vec<(f64, Health)>,
    texts: Vec<(f64, &'static str)>,
    seen: Vec<f64>,
}
impl ScanBackend for RecordingBackend {
    type Frame = f64;
    fn read_frame(&mut self, seconds: f64) -> Result<FrameRead<f64>, String> {
        self.seen.push(seconds);
        Ok(FrameRead {
            frame: Some(seconds),
            seconds: 0.001,
        })
    }
    fn panel_risk(&self, frame: &f64) -> bool {
        self.panels.contains(frame)
    }
    fn health(&self, frame: &f64) -> Health {
        self.states
            .iter()
            .find(|(t, _)| t == frame)
            .map_or(Health::Unknown, |(_, h)| *h)
    }
    fn recognize(
        &mut self,
        frame: &f64,
        _roi: [f64; 4],
        _width: u32,
    ) -> Result<Recognition, String> {
        self.recognized.push(*frame);
        Ok(Recognition {
            text: self
                .texts
                .iter()
                .find(|(t, _)| t == frame)
                .map_or("普通HUD文字", |(_, text)| *text)
                .into(),
            scores: "0.990".into(),
            seconds: 0.01,
            frame_seconds: 0.0,
        })
    }
    fn gate(&mut self, _frame: &f64, _config: &OcrConfig) -> Result<GateResult, String> {
        Ok(GateResult {
            passed: true,
            reason: "passed".into(),
        })
    }
    fn now(&mut self) -> f64 {
        0.0
    }
}

#[test]
fn non_target_text_does_not_expand_adaptive_schedule() {
    let config = OcrConfig {
        sampling_mode: "adaptive".into(),
        priority_window: vec![],
        ..Default::default()
    };
    let mut backend = RecordingBackend::default();
    let report =
        detect_events(&mut backend, &default_language_profile(), 8.0, &[], &config).unwrap();
    assert_eq!(backend.seen, vec![0.0, 4.0, 8.0]);
    assert_eq!(report.detections.len(), 1);
    assert_eq!(report.detections[0].event_sec, None);
    assert_eq!(report.detections[0].method, "paddle-not-target-text");
    assert_eq!(report.stats.ocr_requests, 3);
}

#[derive(Deserialize)]
struct Fixture {
    cases: Vec<Case>,
}
#[derive(Deserialize)]
struct Case {
    name: String,
    config: OcrConfig,
    duration: f64,
    candidates: Vec<f64>,
    primary: Vec<TextInterval>,
    assist: Vec<TextInterval>,
    #[serde(default = "yes")]
    gate_passed: bool,
    #[serde(default)]
    failed_frames: Vec<f64>,
    expected_detections: serde_json::Value,
    expected_stats: serde_json::Value,
    expected_decodes: usize,
}
fn yes() -> bool {
    true
}
#[derive(Deserialize)]
struct TextInterval {
    start: f64,
    end: f64,
    text: String,
}
struct FixedBackend<'a> {
    case: &'a Case,
    clock: f64,
    decodes: usize,
}
impl ScanBackend for FixedBackend<'_> {
    type Frame = f64;
    fn read_frame(&mut self, sec: f64) -> Result<FrameRead<f64>, String> {
        self.clock += 0.001;
        self.decodes += 1;
        Ok(FrameRead {
            frame: (!self.case.failed_frames.contains(&sec)).then_some(sec),
            seconds: 0.001,
        })
    }
    fn recognize(&mut self, sec: &f64, roi: [f64; 4], _width: u32) -> Result<Recognition, String> {
        self.clock += 0.012;
        let intervals = if roi == self.case.config.assist_roi {
            &self.case.assist
        } else {
            &self.case.primary
        };
        let text = intervals
            .iter()
            .find(|e| e.start <= *sec && *sec <= e.end)
            .map_or("", |e| &e.text);
        Ok(Recognition {
            text: text.into(),
            scores: "0.990".into(),
            seconds: 0.01,
            frame_seconds: 0.002,
        })
    }
    fn gate(&mut self, _frame: &f64, _config: &OcrConfig) -> Result<GateResult, String> {
        self.clock += 0.003;
        Ok(GateResult {
            passed: self.case.gate_passed,
            reason: if self.case.gate_passed {
                "light-brightness-passed"
            } else {
                "light-low-brightness"
            }
            .into(),
        })
    }
    fn now(&mut self) -> f64 {
        self.clock
    }
}
#[test]
fn delayed_eliminations_neither_create_nor_extend_clips() {
    use pubg_ocr_engine::planning::{plan_clips, PlanningConfig, PlanningRequest};
    for (lang, delayed, ordinary) in [
        ("zh-Hans", "你用M416 终于淘汰了 Bravo", "你淘汰了Alpha"),
        ("zh-Hant", "您以M416終於擊殺Bravo", "您擊殺Alpha"),
        ("en", "You\tFINALLY  killed Bravo", "YOU killed Alpha"),
    ] {
        let mut backend = RecordingBackend {
            texts: vec![(2.0, delayed), (12.0, ordinary), (15.0, delayed)],
            ..Default::default()
        };
        let config = OcrConfig {
            coarse_step: 1.0,
            language: lang.into(),
            ..panel_config()
        };
        let report = detect_events(
            &mut backend,
            &language_profile(lang).unwrap(),
            22.0,
            &[],
            &config,
        )
        .unwrap();
        assert_eq!(report.detections.len(), 1, "{lang}");
        assert_eq!(report.detections[0].event_sec, Some(12.0));
        let result = plan_clips(PlanningRequest {
            detections: serde_json::from_value(serde_json::to_value(report.detections).unwrap())
                .unwrap(),
            config: PlanningConfig {
                seconds_before: 3.0,
                seconds_after: 2.0,
                min_event_sec: None,
                molotov_elim_before: None,
                game_lang: lang.into(),
                split_targets: false,
            },
        });
        assert_eq!(result.clips.len(), 1);
        assert_eq!(
            (result.clips[0].start_sec, result.clips[0].end_sec),
            (9.0, 14.0)
        );
    }
}

#[test]
fn multiline_hud_survives_scanner_refinement_and_cache() {
    let mut case = fixtures()
        .cases
        .into_iter()
        .find(|c| c.name == "ocr_cache_shared_by_multiple_subjects")
        .unwrap();
    case.config.target = "self-death".into();
    case.config.language = "zh-Hant".into();
    for interval in &mut case.primary {
        interval.text =
            "HUDNOISE EnemyB\n[TAG]EnemyAlpha以MP5K擊倒您\nOpponentBravo以M416擊倒您".into();
    }
    let mut backend = FixedBackend {
        case: &case,
        clock: 0.0,
        decodes: 0,
    };
    let rules = language_profile("zh-Hant").unwrap();
    let report = detect_events(
        &mut backend,
        &rules,
        case.duration,
        &case.candidates,
        &case.config,
    )
    .unwrap();
    let clean =
        pubg_ocr_engine::events::extract_self_events("[TAG]EnemyAlpha以MP5K擊倒您", Some(&rules));
    assert_eq!(
        report.detections.len(),
        2,
        "different actors must not be merged"
    );
    assert_eq!(report.detections[0].event_key, clean[0].key);
    let other =
        pubg_ocr_engine::events::extract_self_events("OpponentBravo以M416擊倒您", Some(&rules));
    assert_eq!(report.detections[1].event_key, other[0].key);
    assert_eq!(report.detections[0].event_sec, Some(28.0));
    assert_eq!(report.detections[1].event_sec, Some(28.0));
    assert!(
        report.stats.ocr_cache_hits > 0,
        "must exercise cached refinement reads"
    );
}

fn fixtures() -> Fixture {
    serde_json::from_str(include_str!("fixtures/scanner.json")).unwrap()
}
fn assert_value(actual: &serde_json::Value, expected: &serde_json::Value, path: &str) {
    use serde_json::Value;
    match (actual, expected) {
        (Value::Number(a), Value::Number(e)) => assert!(
            (a.as_f64().unwrap() - e.as_f64().unwrap()).abs() < 1e-9,
            "{path}: {a} != {e}"
        ),
        (Value::Object(a), Value::Object(e)) => {
            assert_eq!(
                a.keys().collect::<Vec<_>>(),
                e.keys().collect::<Vec<_>>(),
                "{path}: report fields"
            );
            for (key, value) in a {
                assert_value(value, &e[key], &format!("{path}.{key}"));
            }
        }
        (Value::Array(a), Value::Array(e)) => {
            assert_eq!(a.len(), e.len(), "{path}: array length");
            for (i, (a, e)) in a.iter().zip(e).enumerate() {
                assert_value(a, e, &format!("{path}[{i}]"));
            }
        }
        _ => assert_eq!(actual, expected, "{path}"),
    }
}
#[test]
fn completed_adaptive_scan_profile_uses_final_work_not_last_detection_snapshot() {
    let case = fixtures()
        .cases
        .into_iter()
        .find(|c| c.name == "adaptive_target_seeds_do_not_recurse")
        .unwrap();
    let mut backend = FixedBackend {
        case: &case,
        clock: 0.0,
        decodes: 0,
    };
    let report = detect_events(
        &mut backend,
        &language_profile(&case.config.language).unwrap(),
        case.duration,
        &case.candidates,
        &case.config,
    )
    .unwrap();
    assert_eq!(report.detections[0].ocr_requests, 2);
    assert!((report.detections[0].ocr_seconds - 0.02).abs() < 1e-9);
    assert_eq!(report.stats.ocr_requests, 7);
    assert!((report.work.ocr_seconds - 0.07).abs() < 1e-9);
    assert!((report.work.detect_seconds - backend.clock).abs() < 1e-9);
    let mut current = pubg_ocr_engine::reports::ScanTelemetry::default();
    current.add_current(&report.stats, &report.work);
    let p = serde_json::to_value(current).unwrap();
    assert_eq!(p["ocr_requests"], 7);
    assert!((p["ocr_predict_seconds_sum"].as_f64().unwrap() - 0.07).abs() < 1e-9);
    assert_eq!(p["refine_calls"], report.stats.refine_calls);
    assert_eq!(p["assist_calls"], report.stats.assist_calls);
}

#[test]
fn own_followup_uses_inclusive_fifteen_second_window() {
    let config = OcrConfig {
        target: "both".into(),
        candidate_step: 1.0,
        coarse_step: 1.0,
        priority_window: vec![[30.0, 46.0]],
        no_full_scan: true,
        refine_before: 0.0,
        assist_max_frames: Some(0),
        ..Default::default()
    };
    for (sec, kill, count) in [
        (40.0, "你用M416淘汰了EnemyA", 1),
        (45.0, "你用M416淘汰了EnemyA", 1),
        (46.0, "你用M416淘汰了EnemyA", 2),
        (40.0, "你用M416淘汰了OtherPlayer", 2),
    ] {
        let mut backend = RecordingBackend {
            texts: vec![(30.0, "你用M416击倒了EnemyA"), (sec, kill)],
            ..Default::default()
        };
        let report = detect_events(
            &mut backend,
            &default_language_profile(),
            60.0,
            &[],
            &config,
        )
        .unwrap();
        assert_eq!(report.detections.len(), count, "{sec}: {kill}");
        assert_eq!(report.detections[0].event_sec, Some(30.0));
    }
}

fn run_case(case: &Case) {
    let mut backend = FixedBackend {
        case,
        clock: 0.0,
        decodes: 0,
    };
    let rules = language_profile(&case.config.language).unwrap();
    let report = detect_events(
        &mut backend,
        &rules,
        case.duration,
        &case.candidates,
        &case.config,
    )
    .unwrap();
    let mut current = pubg_ocr_engine::reports::ScanTelemetry::default();
    current.add_current(&report.stats, &report.work);
    let current = serde_json::to_value(current).unwrap();
    for field in [
        "ocr_requests",
        "ocr_successes",
        "ocr_skipped",
        "ocr_cache_hits",
        "refine_calls",
        "assist_calls",
    ] {
        assert_eq!(
            current[field], case.expected_stats[field],
            "{}.current.{field}",
            case.name
        );
    }
    for (field, expected) in [
        ("refine_ocr_seconds_sum", "refine_ocr_seconds"),
        ("assist_ocr_seconds_sum", "assist_ocr_seconds"),
    ] {
        assert!(
            (current[field].as_f64().unwrap() - case.expected_stats[expected].as_f64().unwrap())
                .abs()
                < 1e-9,
            "{}.current.{field}",
            case.name
        );
    }
    assert_value(
        &serde_json::to_value(report.detections).unwrap(),
        &case.expected_detections,
        &case.name,
    );
    assert_value(
        &serde_json::to_value(report.stats).unwrap(),
        &case.expected_stats,
        &format!("{}.stats", case.name),
    );
    assert_eq!(
        backend.decodes, case.expected_decodes,
        "{} decoded frames",
        case.name
    );
}
macro_rules! baseline {
    ($($name:ident),* $(,)?) => { $(
        #[test]
        fn $name() {
            let fixture = fixtures();
            run_case(fixture.cases.iter().find(|case| case.name == stringify!($name)).unwrap());
        }
    )* };
}
baseline!(
    non_target_adaptive,
    backward_refine,
    multiple_ids_refine,
    bare_assist_is_not_subject_evidence,
    same_subject_assist_suppresses,
    different_subject_assist_keeps,
    adaptive_target_seeds_do_not_recurse,
    own_followup_suppressed,
    own_different_subject_kept,
    self_followup_any_actor_suppressed,
    later_direct_kill_kept,
    english_headshot_followup,
    close_suffix_noise,
    short_prefix_is_distinct,
    max_ocr_calls,
    min_ocr_interval,
    refine_frame_budget,
    refine_time_budget,
    assist_frame_budget,
    assist_time_budget,
    shared_frame_primary_assist,
    ocr_cache_before_budget,
    gate_skips_without_ocr,
    gate_timing_passed,
    single_frame_failure_continues,
    adaptive_candidate_boundary,
    millisecond_refine_rounding,
    ocr_cache_shared_by_multiple_subjects,
    frame_fifo_retains_recent_assist_samples
);

#[test]
fn scanning_same_backend_twice_has_fresh_source_caches_and_budgets() {
    let case = fixtures()
        .cases
        .into_iter()
        .find(|c| c.name == "max_ocr_calls")
        .unwrap();
    let mut backend = FixedBackend {
        case: &case,
        clock: 0.0,
        decodes: 0,
    };
    let rules = language_profile(&case.config.language).unwrap();
    let first = detect_events(&mut backend, &rules, case.duration, &[], &case.config).unwrap();
    let second = detect_events(&mut backend, &rules, case.duration, &[], &case.config).unwrap();
    assert_eq!(first.stats, second.stats);
    assert_eq!(backend.decodes, case.expected_decodes * 2);
}

#[test]
fn invalid_configuration_fails_before_touching_media() {
    let valid = OcrConfig::default();
    let invalid = [
        OcrConfig {
            roi: [0.8, 0.1, 0.2, 0.3],
            ..valid.clone()
        },
        OcrConfig {
            scan_start: 4.0,
            scan_end: Some(4.0),
            ..valid.clone()
        },
        OcrConfig {
            coarse_step: 0.0,
            ..valid.clone()
        },
        OcrConfig {
            refine_max_seconds: Some(f64::NAN),
            ..valid.clone()
        },
        OcrConfig {
            decoded_frame_cache_size: 0,
            ..valid.clone()
        },
        OcrConfig {
            sampling_mode: "unknown".into(),
            ..valid.clone()
        },
        OcrConfig {
            scan_start: f64::NAN,
            ..valid.clone()
        },
        OcrConfig {
            scan_end: Some(f64::INFINITY),
            ..valid.clone()
        },
        OcrConfig {
            priority_window: vec![[1.0, f64::INFINITY]],
            ..valid.clone()
        },
        OcrConfig {
            roi: [0.1, 0.1, f64::NAN, 0.9],
            ..valid.clone()
        },
        OcrConfig {
            candidate_lookback: f64::INFINITY,
            ..valid.clone()
        },
        OcrConfig {
            refine_max_seconds: Some(f64::INFINITY),
            ..valid.clone()
        },
    ];
    let mut backend = RecordingBackend::default();
    for config in invalid {
        assert!(
            detect_events(&mut backend, &default_language_profile(), 8.0, &[], &config).is_err()
        );
    }
    assert!(backend.seen.is_empty());
    assert!(serde_json::from_str::<OcrConfig>(r#"{"ocr_max_calls":-1}"#).is_err());
    assert!(serde_json::from_str::<OcrConfig>(r#"{"ocr_width":-1}"#).is_err());
}

struct FailingBackend {
    stage: &'static str,
}
impl ScanBackend for FailingBackend {
    type Frame = ();
    fn read_frame(&mut self, _sec: f64) -> Result<FrameRead<()>, String> {
        if self.stage == "source" {
            Err("video unreadable".into())
        } else {
            Ok(FrameRead {
                frame: Some(()),
                seconds: 0.0,
            })
        }
    }
    fn recognize(&mut self, _: &(), _: [f64; 4], _: u32) -> Result<Recognition, String> {
        Err("model inference failed".into())
    }
    fn gate(&mut self, _: &(), _: &OcrConfig) -> Result<GateResult, String> {
        Err("gate failed".into())
    }
    fn now(&mut self) -> f64 {
        0.0
    }
}
#[test]
fn source_model_and_gate_errors_are_not_clean_no_event_scans() {
    for (stage, error) in [
        ("source", "video unreadable"),
        ("model", "model inference failed"),
        ("gate", "gate failed"),
    ] {
        let config = OcrConfig {
            brightness_gate: stage == "gate",
            ..Default::default()
        };
        let result = detect_events(
            &mut FailingBackend { stage },
            &default_language_profile(),
            1.0,
            &[],
            &config,
        );
        assert_eq!(result.unwrap_err(), error);
    }
}

#[test]
fn knock_event_time_backtracks_to_matching_downed_transition() {
    struct DelayedKnockBackend {
        downed_ranges: Vec<(f64, f64)>,
        unknown_after: Option<f64>,
        missing_after: Option<f64>,
    }
    impl ScanBackend for DelayedKnockBackend {
        type Frame = f64;
        fn read_frame(&mut self, sec: f64) -> Result<FrameRead<f64>, String> {
            Ok(FrameRead {
                frame: Some(sec),
                seconds: 0.0,
            })
        }
        fn health(&self, sec: &f64) -> Health {
            if self.unknown_after.is_some_and(|at| *sec < at) {
                Health::Unknown
            } else if self.missing_after.is_some_and(|at| *sec >= at) {
                Health::Missing
            } else if self
                .downed_ranges
                .iter()
                .any(|(start, end)| *sec >= *start && *sec < *end)
            {
                Health::Downed
            } else {
                Health::Normal
            }
        }
        fn recognize(&mut self, sec: &f64, _: [f64; 4], _: u32) -> Result<Recognition, String> {
            Ok(Recognition {
                text: if (*sec - 36.0).abs() < 1e-6 {
                    "Enemy以M416擊倒您"
                } else {
                    ""
                }
                .into(),
                scores: "0.99".into(),
                seconds: 0.0,
                frame_seconds: 0.0,
            })
        }
        fn gate(&mut self, _: &f64, _: &OcrConfig) -> Result<GateResult, String> {
            Ok(GateResult {
                passed: true,
                reason: "passed".into(),
            })
        }
        fn now(&mut self) -> f64 {
            0.0
        }
    }
    let config = OcrConfig {
        scan_start: 36.0,
        scan_end: Some(37.0),
        priority_window: vec![],
        coarse_step: 1.0,
        refine_before: 6.0,
        refine_search_step: 0.5,
        refine_step: 0.5,
        ..Default::default()
    };
    let report = detect_events(
        &mut DelayedKnockBackend {
            downed_ranges: vec![(30.1, 37.0)],
            unknown_after: None,
            missing_after: None,
        },
        &language_profile("zh-Hant").unwrap(),
        37.0,
        &[],
        &config,
    )
    .unwrap();
    let sec = report.detections[0].event_sec.unwrap();
    assert!(
        (30.05..=30.15).contains(&sec),
        "expected health transition near 30.1s, got {sec}"
    );
    let report = detect_events(
        &mut DelayedKnockBackend {
            downed_ranges: vec![(30.1, 35.55), (35.85, 37.0)],
            unknown_after: None,
            missing_after: None,
        },
        &language_profile("zh-Hant").unwrap(),
        37.0,
        &[],
        &config,
    )
    .unwrap();
    let second_knock = report.detections[0].event_sec.unwrap();
    assert!(
        (35.8..=35.9).contains(&second_knock),
        "must not cross a short recovery: {second_knock}"
    );
    for config in [
        OcrConfig {
            refine_max_frames: Some(0),
            ..config.clone()
        },
        OcrConfig {
            refine_max_seconds: Some(0.0),
            ..config.clone()
        },
    ] {
        let report = detect_events(
            &mut DelayedKnockBackend {
                downed_ranges: vec![(30.1, 37.0)],
                unknown_after: None,
                missing_after: None,
            },
            &language_profile("zh-Hant").unwrap(),
            37.0,
            &[],
            &config,
        )
        .unwrap();
        assert_eq!(
            report.detections[0].event_sec,
            Some(36.0),
            "budget exhaustion must retain the text timestamp"
        );
    }
    let report = detect_events(
        &mut DelayedKnockBackend {
            downed_ranges: vec![(30.1, 37.0)],
            unknown_after: Some(36.0),
            missing_after: None,
        },
        &language_profile("zh-Hant").unwrap(),
        37.0,
        &[],
        &config,
    )
    .unwrap();
    assert_eq!(
        report.detections[0].event_sec,
        Some(36.0),
        "unknown health evidence must retain the text timestamp"
    );
    let report = detect_events(
        &mut DelayedKnockBackend {
            downed_ranges: vec![(30.1, 37.0)],
            unknown_after: None,
            missing_after: Some(35.9),
        },
        &language_profile("zh-Hant").unwrap(),
        37.0,
        &[],
        &config,
    )
    .unwrap();
    assert_eq!(
        report.detections[0].event_sec,
        Some(36.0),
        "missing health evidence must retain the text timestamp"
    );
}

fn panel_config() -> OcrConfig {
    OcrConfig {
        scan_start: 2.0,
        priority_window: vec![],
        refine_before: 0.0,
        assist_max_frames: Some(0),
        target: "both".into(),
        ..Default::default()
    }
}
#[test]
fn panel_knock_requires_new_downed_state() {
    use Health::*;
    for (prior, after, expected) in [
        (Normal, Normal, None),
        (Downed, Downed, None),
        (Unknown, Downed, None),
        (Normal, Downed, Some(2.0)),
    ] {
        let mut backend = RecordingBackend {
            panels: vec![2.0],
            states: vec![(1.5, prior), (2.0, prior), (2.5, after)],
            texts: vec![(2.0, "Enemy以M416擊倒您")],
            ..Default::default()
        };
        let report = detect_events(
            &mut backend,
            &language_profile("zh-Hant").unwrap(),
            4.0,
            &[],
            &panel_config(),
        )
        .unwrap();
        assert_eq!(report.detections[0].event_sec, expected);
        assert_eq!(backend.recognized, [2.0]);
    }
}

#[test]
fn panel_death_requires_visible_then_consecutive_missing() {
    use Health::*;
    for (prior, start, middle, end, expected) in [
        (Normal, Missing, Missing, Normal, None),
        (Normal, Normal, Missing, Missing, Some(2.0)),
        (Downed, Downed, Missing, Missing, Some(2.0)),
        (Missing, Missing, Missing, Missing, None),
        (Normal, Normal, Unknown, Missing, None),
        (Normal, Normal, Missing, Normal, None),
    ] {
        let mut backend = RecordingBackend {
            panels: vec![2.0],
            states: vec![(1.5, prior), (2.0, start), (2.5, middle), (3.0, end)],
            texts: vec![(2.0, "Enemy以M416擊殺您")],
            ..Default::default()
        };
        let report = detect_events(
            &mut backend,
            &language_profile("zh-Hant").unwrap(),
            4.0,
            &[],
            &panel_config(),
        )
        .unwrap();
        assert_eq!(report.detections[0].event_sec, expected);
        assert_eq!(backend.recognized, [2.0]);
    }
}

const OWN: &str = "您以M416擊殺EnemyAlpha";
#[test]
fn panel_own_requires_same_action_and_subject_on_clean_frame() {
    for (first, second, panels, expected, reads) in [
        (
            "您以M416擊倒EnemyAlpha",
            "您以M416擊殺Bravo",
            vec![2.0],
            None,
            vec![2.0, 1.0, 2.5],
        ),
        (OWN, "", vec![2.0], Some(2.0), vec![2.0, 1.0]),
        (OWN, OWN, vec![2.0, 1.0], Some(2.0), vec![2.0, 2.5]),
        (OWN, OWN, vec![2.0, 1.0, 2.5], None, vec![2.0]),
    ] {
        let mut backend = RecordingBackend {
            panels,
            texts: vec![(2.0, OWN), (1.0, first), (2.5, second)],
            ..Default::default()
        };
        let report = detect_events(
            &mut backend,
            &language_profile("zh-Hant").unwrap(),
            4.0,
            &[],
            &panel_config(),
        )
        .unwrap();
        assert_eq!(report.detections[0].event_sec, expected);
        assert_eq!(backend.recognized, reads);
        assert_eq!(report.stats.ocr_requests, reads.len());
    }
}

#[test]
fn repeated_panel_does_not_spend_more_probes_or_hide_later_clean_hit() {
    let mut backend = RecordingBackend {
        panels: vec![2.0, 3.0],
        texts: vec![(2.0, OWN), (3.0, OWN), (4.0, OWN)],
        ..Default::default()
    };
    let config = OcrConfig {
        coarse_step: 1.0,
        ..panel_config()
    };
    let report = detect_events(
        &mut backend,
        &language_profile("zh-Hant").unwrap(),
        4.0,
        &[],
        &config,
    )
    .unwrap();
    assert_eq!(report.detections[0].event_sec, Some(4.0));
    assert_eq!(backend.recognized, [2.0, 1.0, 2.5, 3.0, 4.0]);
}

#[test]
fn refined_panel_keeps_clean_coarse_knock_unless_confirmed() {
    for (state, expected) in [(Health::Normal, 2.0), (Health::Downed, 1.0)] {
        let mut backend = RecordingBackend {
            panels: vec![1.0],
            states: vec![(0.5, Health::Normal), (1.0, state)],
            texts: vec![
                (2.0, "Enemy以M416擊倒您"),
                (1.0, "Enemy以M416擊倒您\nOther"),
            ],
            ..Default::default()
        };
        let config = OcrConfig {
            refine_before: 1.0,
            refine_search_step: 1.0,
            ..panel_config()
        };
        let report = detect_events(
            &mut backend,
            &language_profile("zh-Hant").unwrap(),
            4.0,
            &[],
            &config,
        )
        .unwrap();
        assert_eq!(report.detections[0].event_sec, Some(expected));
        assert_eq!(report.detections[0].text.contains("Other"), expected == 1.0);
    }
}

#[test]
fn refined_panel_reuses_clean_coarse_hit_even_at_budget_limit() {
    let mut backend = RecordingBackend {
        panels: vec![1.0],
        texts: vec![(2.0, OWN), (1.0, OWN)],
        ..Default::default()
    };
    let config = OcrConfig {
        refine_before: 1.0,
        refine_search_step: 1.0,
        ocr_max_calls: Some(2),
        decoded_frame_cache_size: 1,
        ..panel_config()
    };
    let report = detect_events(
        &mut backend,
        &language_profile("zh-Hant").unwrap(),
        4.0,
        &[],
        &config,
    )
    .unwrap();
    assert_eq!(report.detections[0].event_sec, Some(1.0));
    assert_eq!(backend.seen, [2.0, 1.0]);
    assert_eq!(report.stats.ocr_cache_hits, 1);
}

#[test]
fn panel_zone_knock_and_death_use_distinct_health_evidence() {
    use Health::*;
    for (text, state, expected) in [
        ("您於遊戲區域外倒地", Downed, Some(2.0)),
        ("您於遊戲區域外死亡", Downed, None),
        ("您於遊戲區域外死亡", Missing, Some(2.0)),
    ] {
        let mut backend = RecordingBackend {
            panels: vec![2.0],
            states: vec![(1.5, Normal), (2.0, state), (2.5, state)],
            texts: vec![(2.0, text)],
            ..Default::default()
        };
        let report = detect_events(
            &mut backend,
            &language_profile("zh-Hant").unwrap(),
            2.5,
            &[],
            &panel_config(),
        )
        .unwrap();
        assert_eq!(report.detections[0].event_sec, expected);
    }
}

#[test]
fn repeated_mutual_knock_against_same_opponent_keeps_each_direction_once() {
    let mutual = "您以M416擊倒EnemyAlpha\nEnemyAlpha以M416擊倒您";
    let mut backend = RecordingBackend {
        panels: vec![2.0, 3.0],
        states: vec![(1.5, Health::Normal), (2.0, Health::Downed)],
        texts: vec![
            (1.0, "您以M416擊倒EnemyAlpha"),
            (2.0, mutual),
            (3.0, mutual),
        ],
        ..Default::default()
    };
    let config = OcrConfig {
        coarse_step: 1.0,
        ..panel_config()
    };
    let report = detect_events(
        &mut backend,
        &language_profile("zh-Hant").unwrap(),
        3.0,
        &[],
        &config,
    )
    .unwrap();
    let mut events = report
        .detections
        .iter()
        .map(|d| (d.target.as_str(), d.event_sec))
        .collect::<Vec<_>>();
    events.sort_by_key(|e| e.0);
    assert_eq!(events, [("own-kill", Some(2.0)), ("self-death", Some(2.0))]);
}

#[test]
fn panel_confirms_simultaneous_targets_independently() {
    use Health::*;
    for (after, clean, targets) in [
        (Normal, OWN, vec!["own-kill"]),
        (Downed, "", vec!["self-death"]),
        (Downed, OWN, vec!["own-kill", "self-death"]),
    ] {
        let mut backend = RecordingBackend {
            panels: vec![2.0],
            states: vec![(1.5, Normal), (2.0, after)],
            texts: vec![
                (2.0, "您以M416擊殺EnemyAlpha\nEnemy以M416擊倒您"),
                (1.0, clean),
            ],
            ..Default::default()
        };
        let report = detect_events(
            &mut backend,
            &language_profile("zh-Hant").unwrap(),
            4.0,
            &[],
            &panel_config(),
        )
        .unwrap();
        let mut actual = report
            .detections
            .iter()
            .map(|d| {
                assert_eq!(d.event_sec, Some(2.0));
                d.target.as_str()
            })
            .collect::<Vec<_>>();
        actual.sort();
        assert_eq!(actual, targets);
    }
}

#[test]
fn clean_multiline_notification_stops_probes_and_respects_ocr_budget() {
    for (limit, expected) in [(1, None), (2, Some(2.0))] {
        let mut backend = RecordingBackend {
            panels: vec![2.0],
            texts: vec![
                (2.0, OWN),
                (1.0, "您以M416擊殺EnemyAlpha\nBravo以M416擊倒您"),
            ],
            ..Default::default()
        };
        let config = OcrConfig {
            ocr_max_calls: Some(limit),
            ..panel_config()
        };
        let report = detect_events(
            &mut backend,
            &language_profile("zh-Hant").unwrap(),
            4.0,
            &[],
            &config,
        )
        .unwrap();
        assert_eq!(report.detections[0].event_sec, expected);
        assert_eq!(backend.seen.len(), limit);
        assert_eq!(report.stats.ocr_requests, limit);
    }
}
