use pubg_ocr_engine::media_output::{cleanup_stale_partials, MediaOutput};
use std::fs;
#[test]
fn staging_failure_preserves_existing_output_and_cleans_only_owned_partials() {
    let root = std::env::temp_dir().join(format!("pubg-stage-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let src = root.join("original.mp4");
    let dest = root.join("merged.mp4");
    fs::write(&src, b"precious original").unwrap();
    fs::write(&dest, b"previous complete output").unwrap();
    let temp;
    {
        let staging = MediaOutput::reserve(&dest, true, &[src.clone()]).unwrap();
        temp = staging.temporary().to_path_buf();
        fs::write(&temp, b"half encoded").unwrap();
    }
    assert!(!temp.exists());
    assert_eq!(fs::read(&dest).unwrap(), b"previous complete output");
    assert_eq!(fs::read(&src).unwrap(), b"precious original");
    let uncreated = root.join("new.mp4");
    {
        let staging = MediaOutput::reserve(&uncreated, false, &[src.clone()]).unwrap();
        assert!(
            !uncreated.exists(),
            "hard kill must not leave an empty final filename"
        );
        assert!(staging
            .temporary()
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with(".partial"));
    }
    assert!(!uncreated.exists());
    let staging = MediaOutput::reserve(&uncreated, false, &[src.clone()]).unwrap();
    fs::write(staging.temporary(), b"owned complete").unwrap();
    fs::write(&uncreated, b"other process output").unwrap();
    assert!(staging.publish(&[src.clone()], false).is_err());
    assert_eq!(fs::read(&uncreated).unwrap(), b"other process output");
    let staging = MediaOutput::reserve(&dest, true, &[src.clone()]).unwrap();
    fs::write(staging.temporary(), b"new complete output").unwrap();
    staging.publish(&[src.clone()], false).unwrap();
    assert_eq!(fs::read(&dest).unwrap(), b"new complete output");
    assert!(MediaOutput::reserve(&src, true, &[src.clone()]).is_err());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn reserve_skips_preexisting_partial_directories_for_same_pid() {
    let pid = std::process::id();
    let root = std::env::temp_dir().join(format!("pubg-stage-collision-{pid}"));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let src = root.join("input.mp4");
    let dest = root.join("output.mp4");
    fs::write(&src, b"source").unwrap();

    // Pre-populate a range of .partial directories for the current PID to simulate
    // leftover staging dirs after a crash + PID reuse.
    for seq in 0..32 {
        fs::create_dir(root.join(format!(".pubg-trim-{pid}-{seq}.partial"))).unwrap();
    }

    let staging = MediaOutput::reserve(&dest, true, &[src.clone()]).unwrap();
    let staging_dir = staging.temporary().parent().unwrap().to_path_buf();
    assert!(staging_dir.exists());
    fs::write(staging.temporary(), b"encoded").unwrap();
    staging.publish(&[src], false).unwrap();
    assert_eq!(fs::read(&dest).unwrap(), b"encoded");
    assert!(!staging_dir.exists());

    // Pre-existing directories owned by the current PID must not be deleted by cleanup.
    assert!(root.join(format!(".pubg-trim-{pid}-0.partial")).exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn cleanup_stale_partials_removes_dead_pid_but_keeps_live_and_unrelated() {
    let pid = std::process::id();
    let root = std::env::temp_dir().join(format!("pubg-stage-cleanup-{pid}"));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();

    let live_dir = root.join(format!(".pubg-trim-{pid}-9999.partial"));
    let unrelated_dir = root.join("keep-me.partial");
    fs::create_dir(&live_dir).unwrap();
    fs::create_dir(&unrelated_dir).unwrap();

    // Use a PID that is guaranteed not to exist (Windows PIDs are multiples of 4,
    // and u32::MAX - 1 is never a valid live PID on Windows/Linux).
    let dead_dir = root.join(format!(".pubg-trim-{}-0.partial", u32::MAX - 1));
    fs::create_dir(&dead_dir).unwrap();
    fs::write(dead_dir.join("output.mp4"), b"stale").unwrap();

    cleanup_stale_partials(&root);

    assert!(live_dir.exists(), "must not delete current process partial");
    assert!(
        unrelated_dir.exists(),
        "must not delete unrelated directory"
    );
    #[cfg(any(windows, target_os = "linux"))]
    assert!(
        !dead_dir.exists(),
        "must remove stale partial from dead PID"
    );

    fs::remove_dir_all(root).unwrap();
}
