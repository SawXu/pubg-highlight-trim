use clap::CommandFactory;
use pubg_ocr_engine::config::Config;
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn collect_public_long_options() -> BTreeSet<String> {
    let cmd = Config::command();
    let mut flags = BTreeSet::new();
    for arg in cmd.get_arguments() {
        if arg.is_hide_set() {
            continue;
        }
        if let Some(long) = arg.get_long() {
            if matches!(long, "help" | "version") {
                continue;
            }
            flags.insert(format!("--{long}"));
        }
        if let Some(aliases) = arg.get_all_aliases() {
            for alias in aliases {
                flags.insert(format!("--{alias}"));
            }
        }
    }
    flags
}

#[test]
fn readme_cli_options_match_config() {
    let root = repo_root();
    let flags = collect_public_long_options();
    assert!(
        !flags.is_empty(),
        "Config should expose public CLI long options"
    );

    for readme_name in ["README.md", "README_zh.md"] {
        let path = root.join(readme_name);
        let content = fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
        let missing: Vec<&str> = flags
            .iter()
            .map(String::as_str)
            .filter(|flag| !content.contains(flag))
            .collect();
        assert!(
            missing.is_empty(),
            "{readme_name} is missing documented CLI options: {missing:?}"
        );
    }
}
