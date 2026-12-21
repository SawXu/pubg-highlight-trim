//! Process cancellation boundary shared by application and media children.
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

pub const EXIT_CODE_CANCELLED: u8 = 130;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelPhase {
    Startup = 0,
    Scan = 1,
    Planning = 2,
    Dedupe = 3,
    Trim = 4,
    Merge = 5,
    Archive = 6,
    Reporting = 7,
}

impl CancelPhase {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Scan,
            2 => Self::Planning,
            3 => Self::Dedupe,
            4 => Self::Trim,
            5 => Self::Merge,
            6 => Self::Archive,
            7 => Self::Reporting,
            _ => Self::Startup,
        }
    }
}

static CANCELLED: AtomicBool = AtomicBool::new(false);
static PHASE: AtomicU8 = AtomicU8::new(CancelPhase::Startup as u8);

pub fn set_phase(phase: CancelPhase) {
    PHASE.store(phase as u8, Ordering::Release);
}

pub fn current_phase() -> CancelPhase {
    CancelPhase::from_u8(PHASE.load(Ordering::Acquire))
}

pub fn message_for_phase(phase: CancelPhase) -> &'static str {
    match phase {
        CancelPhase::Startup => "Processing cancelled during startup.",
        CancelPhase::Scan => "Processing cancelled during scan.",
        CancelPhase::Planning => "Processing cancelled during planning.",
        CancelPhase::Dedupe => "Processing cancelled during deduplication.",
        CancelPhase::Trim => "Processing cancelled during trim; incomplete outputs were discarded.",
        CancelPhase::Merge => "Processing cancelled during merge; originals were not archived.",
        CancelPhase::Archive => "Processing cancelled during archive; originals were not archived.",
        CancelPhase::Reporting => "Processing cancelled while writing reports.",
    }
}

pub fn request() {
    CANCELLED.store(true, Ordering::Release);
}

pub fn is_cancelled() -> bool {
    CANCELLED.load(Ordering::Acquire)
}

pub fn check() -> Result<(), String> {
    if is_cancelled() {
        Err(message_for_phase(current_phase()).into())
    } else {
        Ok(())
    }
}

/// Called by the CLI once, not by library consumers or individual workers.
/// First Ctrl-C requests graceful cancellation (exit code 130); a second Ctrl-C
/// forces immediate exit with code 130.
pub fn install_handler() -> Result<(), String> {
    ctrlc::set_handler(|| {
        if CANCELLED.swap(true, Ordering::AcqRel) {
            let _ = std::io::Write::write_all(
                &mut std::io::stderr(),
                b"Force exiting on second interrupt.\n",
            );
            std::process::exit(EXIT_CODE_CANCELLED as i32);
        }
        let _ = std::io::Write::write_all(
            &mut std::io::stderr(),
            b"Interrupt received; cancelling gracefully (press Ctrl-C again to force exit)...\n",
        );
    })
    .map_err(|e| format!("Could not install cancellation handler: {e}"))
}
