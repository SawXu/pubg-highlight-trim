use clap::{error::ErrorKind, Parser};
use pubg_ocr_engine::{application, config::Config};
use std::process::ExitCode;
fn main() -> ExitCode {
    let c = match Config::try_parse() {
        Ok(c) => c,
        Err(e) if matches!(e.kind(), ErrorKind::DisplayHelp | ErrorKind::DisplayVersion) => {
            let _ =
                std::io::Write::write_all(&mut std::io::stdout().lock(), e.to_string().as_bytes());
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprint!("{e}");
            return ExitCode::from(2);
        }
    };
    if let Err(e) = c.validate_args() {
        eprintln!("{e}");
        return ExitCode::from(2);
    }
    if let Some(path) = c.candidate_csv.as_deref() {
        if let Err(e) = pubg_ocr_engine::source_files::validate_candidate_csv(path) {
            eprintln!("ERROR {e}");
            return ExitCode::from(2);
        }
    }
    if let Err(e) = pubg_ocr_engine::cancellation::install_handler() {
        eprintln!("ERROR {e}");
        return ExitCode::from(1);
    }
    match application::run(c) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("ERROR {e}");
            if pubg_ocr_engine::cancellation::is_cancelled() {
                ExitCode::from(pubg_ocr_engine::cancellation::EXIT_CODE_CANCELLED)
            } else {
                ExitCode::from(1)
            }
        }
    }
}
