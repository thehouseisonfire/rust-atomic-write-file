use crate::{AtomicWriteFile, CommitPhase, OpenOptions, PublicationOutcome};
use std::cell::RefCell;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Stdio};

type PhaseHook = Box<dyn FnMut(CommitPhase) -> io::Result<()>>;

thread_local! {
    static PHASE_HOOK: RefCell<Option<PhaseHook>> = RefCell::new(None);
}

pub(crate) fn phase(phase: CommitPhase) -> io::Result<()> {
    PHASE_HOOK.with_borrow_mut(|hook| hook.as_mut().map_or(Ok(()), |hook| hook(phase)))
}

fn install(hook: impl FnMut(CommitPhase) -> io::Result<()> + 'static) {
    PHASE_HOOK.with(|slot| slot.replace(Some(Box::new(hook))));
}

fn clear_hook() {
    PHASE_HOOK.with(|slot| slot.replace(None));
}

fn write(path: &Path, body: &[u8]) {
    let mut writer = AtomicWriteFile::open(path).unwrap();
    writer.write_all(body).unwrap();
    writer.commit().unwrap();
}

#[test]
fn create_replace_discard_and_drop() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("checkpoint.bin");
    let mut writer = AtomicWriteFile::open(&path).unwrap();
    writer.write_all(b"old").unwrap();
    assert!(!path.exists());
    writer.commit().unwrap();

    let mut writer = AtomicWriteFile::open(&path).unwrap();
    writer.write_all(b"new").unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"old");
    writer.discard().unwrap();

    let mut writer = AtomicWriteFile::open(&path).unwrap();
    writer.write_all(b"drop").unwrap();
    drop(writer);
    assert_eq!(fs::read(&path).unwrap(), b"old");
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);

    write(&path, b"new");
    assert_eq!(fs::read(path).unwrap(), b"new");
}

#[test]
fn explicit_names_require_exclusive_creation_and_distinct_leaves() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("checkpoint.bin");
    let options = OpenOptions::new();
    for invalid in [
        "CHECKPOINT.BIN",
        "../outside",
        "trailing/",
        "nul\0tail",
        ".",
        "",
    ] {
        assert_eq!(
            options
                .open_with_staging_name(&path, invalid)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput,
            "{invalid:?}"
        );
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    }
    let staging = root.path().join("stage.tmp");
    fs::write(&staging, b"foreign").unwrap();
    assert_eq!(
        options
            .open_with_staging_name(&path, "stage.tmp")
            .unwrap_err()
            .kind(),
        io::ErrorKind::AlreadyExists
    );
    assert_eq!(fs::read(&staging).unwrap(), b"foreign");
    fs::remove_file(&staging).unwrap();

    let mut writer = options.open_with_staging_name(&path, "stage.tmp").unwrap();
    writer.write_all(b"retained").unwrap();
    let retained = writer.keep_staging().unwrap();
    assert_eq!(fs::read(retained).unwrap(), b"retained");
    assert!(!path.exists());
    fs::remove_file(staging).unwrap();
    let mut writer = options.open_with_staging_name(&path, "stage.tmp").unwrap();
    writer.write_all(b"published").unwrap();
    writer.commit().unwrap();
    assert_eq!(fs::read(path).unwrap(), b"published");
}

#[test]
fn sync_failure_uses_retention_policy_and_keeps_original_error() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("checkpoint.bin");
    write(&path, b"old");
    for retain in [false, true] {
        let mut options = OpenOptions::new();
        options.retain_staging_on_sync_error(retain);
        let mut writer = options.open_with_staging_name(&path, "stage.tmp").unwrap();
        writer.write_all(b"new").unwrap();
        install(|phase| {
            assert_eq!(phase, CommitPhase::SyncStaging);
            Err(io::Error::from_raw_os_error(5))
        });
        let result = writer.commit_detailed();
        clear_hook();
        let error = result.unwrap_err();
        assert_eq!(error.phase(), CommitPhase::SyncStaging);
        assert_eq!(error.outcome(), PublicationOutcome::NotPublished);
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert_eq!(error.staging_path().is_some(), retain);
        assert_eq!(root.path().join("stage.tmp").exists(), retain);
        assert_eq!(error.into_io_error().raw_os_error(), Some(5));
    }
}

#[test]
fn failed_publication_reports_unknown_and_retains_named_staging() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("checkpoint.bin");
    write(&path, b"old");
    let mut writer = OpenOptions::new()
        .open_with_staging_name(&path, "stage.tmp")
        .unwrap();
    writer.write_all(b"new").unwrap();
    install(|phase| match phase {
        CommitPhase::Publish => Err(io::Error::from_raw_os_error(5)),
        _ => Ok(()),
    });
    let result = writer.commit_detailed();
    clear_hook();
    let error = result.unwrap_err();
    assert_eq!(error.phase(), CommitPhase::Publish);
    assert_eq!(error.outcome(), PublicationOutcome::Unknown);
    assert_eq!(fs::read(error.staging_path().unwrap()).unwrap(), b"new");
    assert_eq!(fs::read(path).unwrap(), b"old");
}

#[cfg(unix)]
#[test]
fn parent_sync_failure_reports_published_and_no_staging() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("checkpoint.bin");
    let mut writer = OpenOptions::new()
        .open_with_staging_name(&path, "stage.tmp")
        .unwrap();
    writer.write_all(b"new").unwrap();
    install(|phase| match phase {
        CommitPhase::SyncParent => Err(io::Error::from_raw_os_error(5)),
        _ => Ok(()),
    });
    let result = writer.commit_detailed();
    clear_hook();
    let error = result.unwrap_err();
    assert_eq!(error.phase(), CommitPhase::SyncParent);
    assert_eq!(error.outcome(), PublicationOutcome::Published);
    assert!(error.staging_path().is_none());
    assert_eq!(fs::read(path).unwrap(), b"new");
}

#[cfg(unix)]
#[test]
fn unix_creates_replacement_with_configured_mode_before_umask() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("checkpoint.bin");
    fs::write(&path, b"old").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    OpenOptions::new()
        .mode(0o600)
        .open(&path)
        .unwrap()
        .commit()
        .unwrap();
    assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o177, 0);
}

#[cfg(all(target_os = "linux", feature = "unnamed-tmpfile"))]
#[test]
fn unnamed_staging_has_a_diagnostic_name_if_post_link_sync_fails() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("checkpoint.bin");
    let mut options = OpenOptions::new();
    options.retain_staging_on_sync_error(true);
    let mut writer = options.open(&path).unwrap();
    assert!(
        writer.staging.path().is_none(),
        "test root must support O_TMPFILE"
    );
    writer.write_all(b"new").unwrap();
    let mut syncs = 0;
    install(move |phase| {
        if phase == CommitPhase::SyncStaging {
            syncs += 1;
            if syncs == 2 {
                return Err(io::Error::from_raw_os_error(5));
            }
        }
        Ok(())
    });
    let result = writer.commit_detailed();
    clear_hook();
    let error = result.unwrap_err();
    assert_eq!(error.outcome(), PublicationOutcome::NotPublished);
    assert_eq!(fs::read(error.staging_path().unwrap()).unwrap(), b"new");
    assert!(!path.exists());
}

#[test]
fn interrupt_child() {
    let Some(mode) = std::env::var_os("XPLAT_INTERRUPT_CHILD_MODE") else {
        return;
    };
    let path = std::env::var_os("XPLAT_INTERRUPT_CHILD_PATH").unwrap();
    let ready = std::env::var_os("XPLAT_INTERRUPT_CHILD_READY").unwrap();
    let stop = move || -> ! {
        fs::write(&ready, b"ready").unwrap();
        loop {
            std::thread::park();
        }
    };
    let mut writer = OpenOptions::new()
        .open_with_staging_name(path, "stage.tmp")
        .unwrap();
    writer.write_all(b"first-").unwrap();
    if mode == "during-write" {
        stop();
    }
    writer.write_all(b"second").unwrap();
    if mode == "after-publish" {
        writer.commit().unwrap();
        stop();
    }
    install(move |phase| {
        if (mode == "sync" && phase == CommitPhase::SyncStaging)
            || (mode == "publish" && phase == CommitPhase::Publish)
        {
            stop();
        }
        Ok(())
    });
    writer.commit().unwrap();
    panic!("child did not reach the requested phase");
}

#[test]
fn process_termination_yields_only_complete_canonical_candidates() {
    let root = tempfile::tempdir().unwrap();
    for existing in [false, true] {
        for mode in ["during-write", "sync", "publish", "after-publish"] {
            let case = tempfile::tempdir_in(root.path()).unwrap();
            let path = case.path().join("checkpoint.bin");
            let ready = case.path().join("ready");
            if existing {
                write(&path, b"old");
            }
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "tests::interrupt_child", "--nocapture"])
                .env("XPLAT_INTERRUPT_CHILD_MODE", mode)
                .env("XPLAT_INTERRUPT_CHILD_PATH", &path)
                .env("XPLAT_INTERRUPT_CHILD_READY", &ready)
                .stdin(Stdio::null())
                .spawn()
                .unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while !ready.exists() && std::time::Instant::now() < deadline {
                if let Some(status) = child.try_wait().unwrap() {
                    panic!("child exited in {mode} before signaling readiness: {status}");
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            child.kill().unwrap();
            child.wait().unwrap();
            assert!(ready.exists(), "child did not signal the {mode} phase");
            if mode == "after-publish" {
                assert_eq!(fs::read(path).unwrap(), b"first-second");
                assert!(!case.path().join("stage.tmp").exists());
            } else {
                if existing {
                    assert_eq!(fs::read(path).unwrap(), b"old");
                } else {
                    assert!(!path.exists());
                }
                let staged = fs::read(case.path().join("stage.tmp")).unwrap();
                let expected: &[u8] = if mode == "during-write" {
                    b"first-"
                } else {
                    b"first-second"
                };
                assert_eq!(staged, expected);
            }
        }
    }
}
