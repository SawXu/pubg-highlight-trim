//! Owned staging for media outputs: failed encoding never replaces an existing result.
use crate::output_files::resolved;
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};
static SEQUENCE: AtomicUsize = AtomicUsize::new(0);
pub struct MediaOutput {
    temporary: PathBuf,
    destination: PathBuf,
    overwrite: bool,
    staging_directory: PathBuf,
}
impl MediaOutput {
    pub fn reserve(destination: &Path, overwrite: bool, inputs: &[PathBuf]) -> io::Result<Self> {
        let destination = resolved(destination)?;
        Self::validate(&destination, inputs)?;
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
            cleanup_stale_partials(parent);
        }
        if !overwrite && destination.exists() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "output already exists",
            ));
        }
        let staging_directory = create_staging_directory(&destination)?;
        let temporary = staging_directory.join("output.mp4");
        Ok(Self {
            temporary,
            destination,
            overwrite,
            staging_directory,
        })
    }
    fn validate(destination: &Path, inputs: &[PathBuf]) -> io::Result<()> {
        let resolved = resolved(destination)?;
        for input in inputs {
            let source = crate::output_files::resolved(input)?;
            if resolved
                .to_string_lossy()
                .eq_ignore_ascii_case(&source.to_string_lossy())
                || (destination.exists() && same_file::is_same_file(destination, input)?)
            {
                return Err(io::Error::other(format!(
                    "Media output must not overwrite an input file: {}",
                    destination.display()
                )));
            }
        }
        Ok(())
    }
    pub fn temporary(&self) -> &Path {
        &self.temporary
    }
    /// Merge's concat list is published under the original public naming scheme.
    pub fn publish(self, inputs: &[PathBuf], concat: bool) -> io::Result<Option<PathBuf>> {
        crate::cancellation::check().map_err(io::Error::other)?;
        Self::validate(&self.destination, inputs)?;
        fs::OpenOptions::new()
            .write(true)
            .open(&self.temporary)?
            .sync_all()?;
        let list = if concat {
            let source = self.temporary.with_extension("concat.txt");
            let dest = self.destination.with_extension("concat.txt");
            Self::validate(&dest, inputs)?;
            publish_file(&source, &dest, self.overwrite)?;
            Some(dest)
        } else {
            None
        };
        publish_file(&self.temporary, &self.destination, self.overwrite)?;
        Ok(list)
    }
}
/// Exclusive publication without an empty final placeholder; hard kill leaves only .partial staging.
pub(crate) fn publish_file(source: &Path, destination: &Path, overwrite: bool) -> io::Result<()> {
    if overwrite {
        return crate::persistent_cache::atomic_replace(source, destination);
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        extern "system" {
            fn MoveFileExW(source: *const u16, destination: *const u16, flags: u32) -> i32;
        }
        let source = source
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>();
        let destination = destination
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>();
        if unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), 0x8) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
    #[cfg(not(windows))]
    {
        fs::hard_link(source, destination)?;
        fs::remove_file(source)
    }
}
impl Drop for MediaOutput {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.temporary);
        let _ = fs::remove_file(self.temporary.with_extension("concat.txt"));
        let _ = fs::remove_dir(&self.staging_directory);
    }
}

fn create_staging_directory(destination: &Path) -> io::Result<PathBuf> {
    let pid = std::process::id();
    for _ in 0..4096 {
        let seq = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let candidate = destination.with_file_name(format!(".pubg-trim-{pid}-{seq}.partial"));
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "unable to allocate unique staging directory",
    ))
}

fn parse_partial_pid(name: &str) -> Option<u32> {
    let rest = name.strip_prefix(".pubg-trim-")?.strip_suffix(".partial")?;
    let (pid_str, seq_str) = rest.split_once('-')?;
    let pid = pid_str.parse::<u32>().ok()?;
    let _seq = seq_str.parse::<usize>().ok()?;
    Some(pid)
}

#[cfg(windows)]
fn is_process_alive(pid: u32) -> bool {
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    const ERROR_INVALID_PARAMETER: i32 = 87;

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut core::ffi::c_void;
        fn GetExitCodeProcess(handle: *mut core::ffi::c_void, exit_code: *mut u32) -> i32;
        fn CloseHandle(handle: *mut core::ffi::c_void) -> i32;
    }

    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        // ERROR_INVALID_PARAMETER means the PID does not exist; any other error
        // (such as ERROR_ACCESS_DENIED) is treated conservatively as alive.
        return io::Error::last_os_error().raw_os_error() != Some(ERROR_INVALID_PARAMETER);
    }
    let mut exit_code: u32 = 0;
    let ok = unsafe { GetExitCodeProcess(handle, &mut exit_code) };
    unsafe { CloseHandle(handle) };
    ok == 0 || exit_code == STILL_ACTIVE
}

#[cfg(target_os = "linux")]
fn is_process_alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

#[cfg(all(not(windows), not(target_os = "linux")))]
fn is_process_alive(_pid: u32) -> bool {
    // Conservative fallback: avoid deleting staging directories when process liveness
    // cannot be verified without external dependencies.
    true
}

/// Best-effort cleanup of stale `.pubg-trim-{pid}-{seq}.partial` directories left behind
/// by terminated processes. Never removes directories owned by the current process or
/// any process that is still alive (or whose liveness cannot be ruled out).
pub fn cleanup_stale_partials(directory: &Path) {
    let current_pid = std::process::id();
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Some(pid) = parse_partial_pid(name) else {
            continue;
        };
        if pid == current_pid || is_process_alive(pid) {
            continue;
        }
        let _ = fs::remove_dir_all(entry.path());
    }
}
