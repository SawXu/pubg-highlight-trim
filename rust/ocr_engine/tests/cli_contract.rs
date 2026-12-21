//! Non-ignored CLI contract gate:
//! 1. Replays `docs/baselines/issue66_cli_contract.json` (`cli_defaults`,
//!    `argument_cases`, `invalid_argument_cases`, `lifecycle_contract`).
//! 2. Locks user-visible behaviors not covered by unit tests:
//!    - No arguments defaults to scanning the current working directory.
//!    - Split-merge default filenames (including Chinese Windows UI locale).
//!    - `Config::priority_windows()` append semantics.
//!    - Cancellation state and error path without requiring a real Ctrl-C signal.

use clap::Parser;
use pubg_ocr_engine::{cancellation, config::Config, output_files::OutputPaths, source_files};
use serde_json::Value;
use std::{fs, path::PathBuf, process::Command};

fn issue66_baseline() -> Value {
    serde_json::from_str(include_str!(
        "../../../docs/baselines/issue66_cli_contract.json"
    ))
    .expect("valid docs/baselines/issue66_cli_contract.json")
}

/// Map a serialized Rust `Config` + derived helpers onto the historical issue66
/// baseline field names (`seconds_before -> before`, `seconds_after -> after`,
/// `priority_window -> priority_windows()`, `merge: false` via `--no-merge`,
/// and Python `jobs: null` -> Rust `"auto"`).
fn assert_config_matches_expected(
    config: &Config,
    expected: &serde_json::Map<String, Value>,
    context: &str,
) {
    let serialized = serde_json::to_value(config).expect("serialize Config");
    let obj = serialized.as_object().expect("Config serializes to object");

    for (key, expected_val) in expected {
        match key.as_str() {
            "seconds_before" => {
                assert_eq!(
                    obj["before"], *expected_val,
                    "{context}: seconds_before -> before"
                );
            }
            "seconds_after" => {
                assert_eq!(
                    obj["after"], *expected_val,
                    "{context}: seconds_after -> after"
                );
            }
            "priority_window" => {
                let actual = serde_json::to_value(config.priority_windows()).unwrap();
                assert_eq!(
                    actual, *expected_val,
                    "{context}: priority_window -> priority_windows()"
                );
            }
            "jobs" => {
                // In Python argparse, jobs=None meant automatic; Rust uses "auto"
                // and stores explicit worker counts as strings (e.g. "2").
                if expected_val.is_null() {
                    assert_eq!(config.jobs, "auto", "{context}: jobs null -> auto");
                } else if let Some(n) = expected_val.as_u64() {
                    assert_eq!(
                        config.jobs,
                        n.to_string(),
                        "{context}: jobs integer -> string"
                    );
                } else {
                    assert_eq!(obj["jobs"], *expected_val, "{context}: jobs");
                }
            }
            "merge" => {
                if *expected_val == Value::Bool(false) {
                    assert!(config.no_merge, "{context}: --no-merge sets no_merge=true");
                    assert!(
                        config.merge.is_none(),
                        "{context}: --no-merge keeps merge=None"
                    );
                    assert!(
                        !config.merge_enabled(true),
                        "{context}: merge_enabled(single)"
                    );
                    assert!(
                        !config.merge_enabled(false),
                        "{context}: merge_enabled(multi)"
                    );
                } else {
                    assert_eq!(obj["merge"], *expected_val, "{context}: merge");
                }
            }
            "sampling_mode" => {
                let actual = serde_json::to_value(config.effective_sampling()).unwrap();
                assert_eq!(
                    actual, *expected_val,
                    "{context}: sampling_mode -> effective_sampling()"
                );
            }
            other => {
                assert!(
                    obj.contains_key(other),
                    "{context}: unexpected issue66 baseline field `{other}` not in Config"
                );
                assert_eq!(obj[other], *expected_val, "{context}: field `{other}`");
            }
        }
    }
}

#[test]
fn issue66_cli_defaults_replay() {
    let baseline = issue66_baseline();
    let defaults = baseline["cli_defaults"]
        .as_object()
        .expect("cli_defaults object");
    let config = Config::parse_from(["pubg-highlight-trim"]);
    assert_config_matches_expected(&config, defaults, "cli_defaults");
}

#[test]
fn issue66_argument_cases_replay() {
    let baseline = issue66_baseline();
    let cases = baseline["argument_cases"]
        .as_array()
        .expect("argument_cases array");
    assert!(!cases.is_empty(), "argument_cases must not be empty");

    for (idx, case) in cases.iter().enumerate() {
        let argv: Vec<&str> = case["argv"]
            .as_array()
            .expect("argv array")
            .iter()
            .map(|v| v.as_str().expect("argv string"))
            .collect();
        let expected = case["expected_parse"]
            .as_object()
            .expect("expected_parse object");
        let config = Config::try_parse_from(
            std::iter::once("pubg-highlight-trim").chain(argv.iter().copied()),
        )
        .unwrap_or_else(|e| panic!("argument_cases[{idx}] {argv:?} failed to parse: {e}"));
        assert_config_matches_expected(
            &config,
            expected,
            &format!("argument_cases[{idx}] {argv:?}"),
        );
    }
}

#[test]
fn issue66_invalid_argument_cases_replay_and_exit_code_2() {
    let baseline = issue66_baseline();
    let cases = baseline["invalid_argument_cases"]
        .as_array()
        .expect("invalid_argument_cases array");
    assert!(
        !cases.is_empty(),
        "invalid_argument_cases must not be empty"
    );

    for (idx, case) in cases.iter().enumerate() {
        let argv: Vec<&str> = case["argv"]
            .as_array()
            .expect("argv array")
            .iter()
            .map(|v| v.as_str().expect("argv string"))
            .collect();
        let expected_exit = case["exit"].as_i64().expect("exit integer") as i32;

        assert!(
            Config::try_parse_from(
                std::iter::once("pubg-highlight-trim").chain(argv.iter().copied())
            )
            .is_err(),
            "invalid_argument_cases[{idx}] {argv:?} must fail parsing"
        );

        let output = Command::new(env!("CARGO_BIN_EXE_pubg_highlight_trim"))
            .args(&argv)
            .output()
            .expect("run pubg_highlight_trim");
        assert_eq!(
            output.status.code(),
            Some(expected_exit),
            "invalid_argument_cases[{idx}] {argv:?}: stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn issue66_lifecycle_contract_invariants() {
    let baseline = issue66_baseline();
    let lc = &baseline["lifecycle_contract"];
    assert_eq!(lc["included_exit"].as_i64(), Some(0));
    assert_eq!(lc["runtime_error_exit"].as_i64(), Some(1));
    assert_eq!(lc["usage_error_exit"].as_i64(), Some(2));
    assert_eq!(lc["normal_no_match_exit"].as_i64(), Some(3));
    assert_eq!(lc["all_unreadable_exit"].as_i64(), Some(4));
    assert_eq!(lc["cancelled_exit"].as_i64(), Some(130));
    assert_eq!(lc["profile_prefix"].as_str(), Some("PROFILE "));
    assert_eq!(lc["summary_encoding"].as_str(), Some("UTF-8 JSON"));
    assert_eq!(lc["csv_encoding"].as_str(), Some("UTF-8 BOM"));
    let prefixes: Vec<&str> = lc["stdout_prefixes"]
        .as_array()
        .expect("stdout_prefixes array")
        .iter()
        .map(|v| v.as_str().expect("stdout prefix string"))
        .collect();
    assert_eq!(
        prefixes,
        vec!["PROGRESS ", "[NN/N] INCLUDE ", "[NN/N] SKIP ", "SUMMARY "]
    );

    // Help and version exit 0 without requiring OCR models or media tools.
    for flag in ["--help", "--version"] {
        let out = Command::new(env!("CARGO_BIN_EXE_pubg_highlight_trim"))
            .arg(flag)
            .output()
            .expect("run pubg_highlight_trim");
        assert_eq!(
            out.status.code(),
            Some(0),
            "{flag} must exit 0: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn priority_windows_appends_user_flags_after_defaults() {
    let default_cfg = Config::parse_from(["pubg-highlight-trim"]);
    assert_eq!(
        default_cfg.priority_windows(),
        vec![[31.0, 43.0], [45.0, 53.0]]
    );

    let custom_cfg = Config::parse_from([
        "pubg-highlight-trim",
        "--priority-window",
        "10:20",
        "--priority-window",
        "60.5:72.25",
    ]);
    assert_eq!(
        custom_cfg.priority_windows(),
        vec![[31.0, 43.0], [45.0, 53.0], [10.0, 20.0], [60.5, 72.25]]
    );
}

#[test]
fn split_merge_default_filenames_match_platform_locale_and_explicit_override() {
    let root = std::env::temp_dir().join(format!(
        "pubg-cli-contract-split-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let sample = root.join("PUBG_2025-01-01_12-00-00.Knockouted.DVR.mp4");
    fs::write(&sample, b"fake").unwrap();

    // Default split-merge naming (no explicit --merge path)
    let out_dir = root.join("out_default");
    let cfg = Config::parse_from([
        "pubg-highlight-trim",
        sample.to_str().unwrap(),
        "--split-merge-by-target",
        "--target",
        "both",
        "-o",
        out_dir.to_str().unwrap(),
    ]);
    let inputs = source_files::select(&cfg).unwrap();
    let plan = OutputPaths::plan(&cfg, &inputs).unwrap();

    let expected_chinese = {
        #[cfg(windows)]
        {
            #[link(name = "kernel32")]
            extern "system" {
                fn GetUserDefaultUILanguage() -> u16;
            }
            unsafe { GetUserDefaultUILanguage() & 0x3ff == 4 }
        }
        #[cfg(not(windows))]
        {
            false
        }
    };
    let expected_names: Vec<(&str, &str)> = if expected_chinese {
        vec![
            ("self-death", "被击杀集锦.mp4"),
            ("own-kill", "击杀集锦.mp4"),
        ]
    } else {
        vec![
            ("self-death", "self-death.mp4"),
            ("own-kill", "own-kill.mp4"),
        ]
    };
    let actual_names: Vec<(String, String)> = plan
        .split_merges
        .iter()
        .map(|(t, p)| {
            (
                t.clone(),
                p.file_name().unwrap().to_string_lossy().into_owned(),
            )
        })
        .collect();
    assert_eq!(
        actual_names,
        expected_names
            .into_iter()
            .map(|(t, n)| (t.to_owned(), n.to_owned()))
            .collect::<Vec<_>>()
    );

    // Explicit --merge path overrides locale-dependent default names
    let custom_merge = out_dir.join("highlights.mp4");
    let cfg_explicit = Config::parse_from([
        "pubg-highlight-trim",
        sample.to_str().unwrap(),
        "--merge",
        custom_merge.to_str().unwrap(),
        "--split-merge-by-target",
        "--target",
        "both",
        "-o",
        out_dir.to_str().unwrap(),
    ]);
    let plan_explicit = OutputPaths::plan(&cfg_explicit, &inputs).unwrap();
    let explicit_names: Vec<(String, String)> = plan_explicit
        .split_merges
        .iter()
        .map(|(t, p)| {
            (
                t.clone(),
                p.file_name().unwrap().to_string_lossy().into_owned(),
            )
        })
        .collect();
    assert_eq!(
        explicit_names,
        vec![
            (
                "self-death".to_owned(),
                "highlights_self-death.mp4".to_owned()
            ),
            ("own-kill".to_owned(), "highlights_own-kill.mp4".to_owned()),
        ]
    );

    fs::remove_dir_all(&root).unwrap();
}

/// Run in an isolated child process so mutating the process current directory
/// cannot affect any other test running in parallel.
#[test]
fn no_args_defaults_to_scanning_current_working_directory() {
    if std::env::var_os("PUBG_CLI_CONTRACT_CWD_CHILD").is_none() {
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "no_args_defaults_to_scanning_current_working_directory",
                "--nocapture",
            ])
            .env("PUBG_CLI_CONTRACT_CWD_CHILD", "1")
            .status()
            .unwrap();
        assert!(status.success(), "cwd child test failed");
        return;
    }

    let root = std::env::temp_dir().join(format!(
        "pubg-cli-contract-cwd-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let matching = root.join("PUBG_2025-01-01_12-00-00.Knockouted.DVR.mp4");
    let ignored = root.join("unrelated.mp4");
    fs::write(&matching, b"fake").unwrap();
    fs::write(&ignored, b"fake").unwrap();

    let prev = std::env::current_dir().unwrap();
    std::env::set_current_dir(&root).unwrap();
    let cfg = Config::parse_from(["pubg-highlight-trim"]);
    assert!(cfg.input.is_none());
    assert!(cfg.files.is_empty());
    let inputs = source_files::select(&cfg).unwrap();
    std::env::set_current_dir(&prev).unwrap();

    assert!(
        inputs.directory_input,
        "no-args must treat cwd as directory input"
    );
    assert!(!inputs.single_file);
    assert_eq!(
        inputs.sources.len(),
        1,
        "only matching NVIDIA DVR file discovered"
    );
    assert_eq!(
        inputs.sources[0]
            .path
            .file_name()
            .unwrap()
            .to_string_lossy(),
        "PUBG_2025-01-01_12-00-00.Knockouted.DVR.mp4"
    );

    fs::remove_dir_all(&root).unwrap();
}

/// Run in an isolated child process because `cancellation::request()` flips a
/// process-global AtomicBool that intentionally cannot be reset.
#[test]
fn cancellation_state_and_check_contract() {
    if std::env::var_os("PUBG_CLI_CONTRACT_CANCEL_CHILD").is_none() {
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cancellation_state_and_check_contract",
                "--nocapture",
            ])
            .env("PUBG_CLI_CONTRACT_CANCEL_CHILD", "1")
            .status()
            .unwrap();
        assert!(status.success(), "cancellation child test failed");
        return;
    }

    assert!(!cancellation::is_cancelled());
    assert!(cancellation::check().is_ok());

    cancellation::set_phase(cancellation::CancelPhase::Scan);
    cancellation::request();

    assert!(cancellation::is_cancelled());
    let err = cancellation::check().expect_err("check() must error after request()");
    assert!(
        err.contains("scan"),
        "expected scan-phase cancellation error message, got: {err}"
    );
    cancellation::set_phase(cancellation::CancelPhase::Trim);
    let trim_err = cancellation::check().expect_err("check() must error in trim phase");
    assert!(
        trim_err.contains("trim"),
        "expected trim-phase cancellation error message, got: {trim_err}"
    );
    cancellation::set_phase(cancellation::CancelPhase::Archive);
    let archive_err = cancellation::check().expect_err("check() must error in archive phase");
    assert!(
        archive_err.contains("originals were not archived"),
        "expected archive-phase cancellation error message, got: {archive_err}"
    );
    assert_eq!(cancellation::EXIT_CODE_CANCELLED, 130);
    // Calling application::run with an already-cancelled process must fail
    // (which pubg_highlight_trim::main maps to ExitCode::from(130)).
    let cfg = Config::parse_from([
        "pubg-highlight-trim",
        PathBuf::from("nonexistent_for_cancel_test.mp4")
            .to_str()
            .unwrap(),
    ]);
    assert!(
        pubg_ocr_engine::application::run(cfg).is_err(),
        "application::run must return Err when cancelled"
    );
}
