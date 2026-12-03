use crate::{CommitPhase, OpenOptions, distinct_ascii_names, invalid_path};
use rand::RngExt;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::FromRawHandle;
use std::path::{Path, PathBuf};
use windows_sys::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS, GENERIC_WRITE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateFileW, DeleteFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_WRITE_THROUGH,
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};

const SLASH: u16 = b'\\' as u16;
const FORWARD_SLASH: u16 = b'/' as u16;
const DOT: u16 = b'.' as u16;
const COLON: u16 = b':' as u16;
const PREFIX: &[u16] = &[SLASH, SLASH, b'?' as u16, SLASH];

#[derive(Debug)]
pub(crate) struct Staging {
    destination: Vec<u16>,
    name: Vec<u16>,
    file: Option<File>,
}

impl Staging {
    pub(crate) fn open(_: &OpenOptions, path: &Path, explicit: Option<&OsStr>) -> io::Result<Self> {
        let (parent, leaf) = destination_parts(path)?;
        let mut destination = parent.clone();
        destination.extend(&leaf);
        destination.push(0);

        let (file, name) = if let Some(name) = explicit {
            let wide = name.encode_wide().collect::<Vec<_>>();
            check_component(&wide)?;
            distinct_ascii_names(&OsString::from_wide(&leaf), name)?;
            if leaf
                .split(|unit| *unit == DOT)
                .next()
                .is_none_or(|base| base.len() <= 8)
            {
                return Err(invalid_path(
                    "explicit staging requires a destination base longer than eight characters",
                ));
            }
            let name = sibling(&parent, &wide);
            (create(&name)?, name)
        } else {
            create_default(&parent, &leaf)?
        };
        Ok(Self {
            destination,
            name,
            file: Some(file),
        })
    }

    pub(crate) fn file(&mut self) -> &mut File {
        self.file.as_mut().expect("writer is live")
    }

    pub(crate) fn path(&self) -> Option<PathBuf> {
        Some(PathBuf::from(OsString::from_wide(
            &self.name[..self.name.len() - 1],
        )))
    }

    pub(crate) fn sync_staging(&mut self) -> io::Result<()> {
        #[cfg(test)]
        crate::tests::phase(CommitPhase::SyncStaging)?;
        // File::sync_all invokes FlushFileBuffers on Windows.
        self.file().sync_all()
    }

    pub(crate) fn prepare(&mut self) -> Result<(), (CommitPhase, io::Error)> {
        self.file.take();
        Ok(())
    }

    pub(crate) fn publish(&mut self) -> io::Result<()> {
        publish_with(|flags| {
            #[cfg(test)]
            crate::tests::phase(CommitPhase::Publish)?;
            move_file(&self.name, &self.destination, flags)
        })
    }

    pub(crate) fn remove(&mut self) -> io::Result<()> {
        self.file.take();
        // SAFETY: name is the owned staging path in NUL-terminated UTF-16.
        if unsafe { DeleteFileW(self.name.as_ptr()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

fn destination_parts(path: &Path) -> io::Result<(Vec<u16>, Vec<u16>)> {
    let mut input = path.as_os_str().encode_wide().collect::<Vec<_>>();
    if input.is_empty() || input.contains(&0) {
        return Err(invalid_path("expected a nonempty local path without NUL"));
    }
    let verbatim = input.starts_with(PREFIX);
    if !verbatim {
        for unit in &mut input {
            if *unit == FORWARD_SLASH {
                *unit = SLASH;
            }
        }
    }
    if verbatim {
        check_absolute(&input[PREFIX.len()..], false)?;
    } else {
        if is_drive_absolute(&input) {
            check_absolute(&input, true)?;
        } else {
            if input.starts_with(&[SLASH]) {
                return Err(invalid_path(
                    "expected a drive-absolute or ordinary relative path",
                ));
            }
            check_components(&input, true)?;
        }
        let absolute = std::path::absolute(PathBuf::from(OsString::from_wide(&input)))?;
        input = absolute.as_os_str().encode_wide().collect();
        if !input.starts_with(PREFIX) {
            input.splice(..0, PREFIX.iter().copied());
        }
        check_absolute(&input[PREFIX.len()..], false)?;
    }

    let split = input
        .iter()
        .rposition(|unit| *unit == SLASH)
        .expect("absolute path")
        + 1;
    let leaf = input.split_off(split);
    Ok((input, leaf))
}

fn is_drive_absolute(path: &[u16]) -> bool {
    matches!(path, [drive, COLON, SLASH, ..] if u8::try_from(*drive).is_ok_and(|byte| byte.is_ascii_alphabetic()))
}

fn check_absolute(path: &[u16], allow_navigation: bool) -> io::Result<()> {
    if !is_drive_absolute(path) {
        return Err(invalid_path("expected a fully qualified local drive path"));
    }
    check_components(&path[3..], allow_navigation)
}

fn check_components(path: &[u16], allow_navigation: bool) -> io::Result<()> {
    let mut components = path.split(|unit| *unit == SLASH).peekable();
    while let Some(part) = components.next() {
        if allow_navigation && components.peek().is_some() && (part == [DOT] || part == [DOT, DOT])
        {
            continue;
        }
        check_component(part)?;
    }
    Ok(())
}

fn check_component(name: &[u16]) -> io::Result<()> {
    let invalid = name.is_empty()
        || name
            .last()
            .is_some_and(|unit| *unit == DOT || *unit == u16::from(b' '))
        || name.iter().any(|unit| {
            *unit < 32 || u8::try_from(*unit).is_ok_and(|byte| b"<>:\"/\\|?*".contains(&byte))
        });
    if invalid || is_device_name(name) {
        return Err(invalid_path("expected an ordinary Windows filename"));
    }
    Ok(())
}

fn is_device_name(name: &[u16]) -> bool {
    let base = name.split(|unit| *unit == DOT).next().unwrap_or_default();
    let end = base
        .iter()
        .rposition(|unit| *unit != u16::from(b' '))
        .map_or(0, |last| last + 1);
    let base = &base[..end];
    let eq_ascii = |wide: &[u16], ascii: &[u8]| {
        wide.len() == ascii.len()
            && wide.iter().zip(ascii).all(|(unit, byte)| {
                u8::try_from(*unit).is_ok_and(|unit| unit.eq_ignore_ascii_case(byte))
            })
    };
    [
        b"CON".as_slice(),
        b"PRN",
        b"AUX",
        b"NUL",
        b"CONIN$",
        b"CONOUT$",
        b"CLOCK$",
    ]
    .iter()
    .any(|reserved| eq_ascii(base, reserved))
        || (base.len() == 4
            && (eq_ascii(&base[..3], b"COM") || eq_ascii(&base[..3], b"LPT"))
            && matches!(base[3], 0x30..=0x39 | 0x00b9 | 0x00b2 | 0x00b3))
}

fn sibling(parent: &[u16], name: &[u16]) -> Vec<u16> {
    let mut result = parent.to_vec();
    result.extend(name);
    result.push(0);
    result
}

fn create_default(parent: &[u16], destination: &[u16]) -> io::Result<(File, Vec<u16>)> {
    let mut rng = rand::rng();
    for _ in 0..64 {
        let value = rng.random_range(0..1_000_000_000_u32);
        // Numeric, 8.3-compatible components have no case-folding aliases.
        let component = format!("87{:06}.{:03}", value / 1000, value % 1000)
            .encode_utf16()
            .collect::<Vec<_>>();
        if component == destination {
            continue;
        }
        let name = sibling(parent, &component);
        match create(&name) {
            Ok(file) => return Ok((file, name)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::from_raw_os_error(ERROR_ALREADY_EXISTS as i32))
}

fn create(path: &[u16]) -> io::Result<File> {
    // SAFETY: path is NUL-terminated UTF-16. Null security attributes use the
    // defaults for this directory and do not make the handle inheritable.
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            GENERIC_WRITE,
            0,
            std::ptr::null(),
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_WRITE_THROUGH,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateFileW succeeded and returned a uniquely owned handle.
    Ok(unsafe { File::from_raw_handle(handle) })
}

fn publish_with(mut publish: impl FnMut(u32) -> io::Result<()>) -> io::Result<()> {
    match publish(MOVEFILE_WRITE_THROUGH) {
        Err(error) if matches!(error.raw_os_error(), Some(code) if code as u32 == ERROR_ALREADY_EXISTS || code as u32 == ERROR_FILE_EXISTS) => {
            publish(MOVEFILE_WRITE_THROUGH | MOVEFILE_REPLACE_EXISTING)
        }
        result => result,
    }
}

fn move_file(source: &[u16], destination: &[u16], flags: u32) -> io::Result<()> {
    // SAFETY: both paths are owned NUL-terminated UTF-16 strings.
    if unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), flags) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn move_retries_only_destination_collision_and_preserves_os_error() {
        let mut flags_seen = Vec::new();
        let error = publish_with(|flags| {
            flags_seen.push(flags);
            let code = if flags == MOVEFILE_WRITE_THROUGH {
                ERROR_ALREADY_EXISTS
            } else {
                5
            };
            Err(io::Error::from_raw_os_error(code as i32))
        })
        .unwrap_err();
        assert_eq!(
            flags_seen,
            [
                MOVEFILE_WRITE_THROUGH,
                MOVEFILE_WRITE_THROUGH | MOVEFILE_REPLACE_EXISTING
            ]
        );
        assert_eq!(error.raw_os_error(), Some(5));

        let mut count = 0;
        let error = publish_with(|_| {
            count += 1;
            Err(io::Error::from_raw_os_error(31))
        })
        .unwrap_err();
        assert_eq!(count, 1);
        assert_eq!(error.raw_os_error(), Some(31));
    }
}

#[cfg(test)]
mod native_tests {
    use super::*;
    use crate::{AtomicWriteFile, PublicationOutcome};
    use std::fs;
    use std::io::Write;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::process::Command;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION,
    };
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, GetShortPathNameW};
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_READ, MapViewOfFile, PAGE_READONLY, UnmapViewOfFile,
    };

    fn write(path: &Path, contents: &[u8]) -> Result<(), crate::CommitError> {
        let mut writer = AtomicWriteFile::open(path).unwrap();
        writer.write_all(contents).unwrap();
        writer.commit_detailed()
    }

    fn short_leaf(path: &Path) -> OsString {
        let input = path
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect::<Vec<_>>();
        let mut output = vec![0; 32_768];
        // SAFETY: input is NUL-terminated and output has the reported writable capacity.
        let length =
            unsafe { GetShortPathNameW(input.as_ptr(), output.as_mut_ptr(), output.len() as u32) }
                as usize;
        assert!(
            length > 0 && length < output.len(),
            "{}",
            io::Error::last_os_error()
        );
        let short = PathBuf::from(OsString::from_wide(&output[..length]));
        short.file_name().unwrap().to_owned()
    }

    #[test]
    fn short_alias_is_never_the_destination() {
        let root = tempfile::tempdir().unwrap();
        let long = root.path().join("long example staged file.tmp");
        fs::write(&long, b"alias probe").unwrap();
        let short = short_leaf(&long);
        if short == long.file_name().unwrap() {
            assert!(
                std::env::var_os("XPLAT_REQUIRE_SHORT_NAMES").is_none(),
                "actual test directory needs short-name creation enabled: {:?}",
                root.path()
            );
            return;
        }
        println!("short-name probe: {:?} -> {:?}", long, short);
        fs::remove_file(&long).unwrap();
        let short_destination = root.path().join(&short);
        assert!(!short_destination.exists());
        assert_eq!(
            OpenOptions::new()
                .open_with_staging_name(&short_destination, long.file_name().unwrap())
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(!long.exists());
        assert!(!short_destination.exists());

        let path = root.path().join("checkpoint.bin");
        let staged = AtomicWriteFile::open(&path)
            .unwrap()
            .keep_staging()
            .unwrap();
        assert_eq!(short_leaf(&staged), staged.file_name().unwrap());
        fs::remove_file(staged).unwrap();
        let mut writer = OpenOptions::new()
            .open_with_staging_name(&path, long.file_name().unwrap())
            .unwrap();
        writer.write_all(b"complete").unwrap();
        assert!(!path.exists());
        writer.commit().unwrap();
        assert_eq!(fs::read(path).unwrap(), b"complete");
    }

    #[test]
    fn validation_rejects_names_before_staging_creation() {
        let root = tempfile::tempdir().unwrap();
        for malformed in [
            "aux.txt",
            "COM¹.log",
            "CONIN$.txt",
            "file:stream",
            "file. ",
            "file.",
            "file\\",
            "file\0tail",
            ".",
        ] {
            let path = root.path().join(malformed);
            assert_eq!(
                AtomicWriteFile::open(path).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        for malformed in [
            r"C:relative",
            r"\relative",
            r"\\server\share\file",
            r"\\.\NUL",
        ] {
            assert_eq!(
                AtomicWriteFile::open(malformed).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[test]
    fn extended_and_non_unicode_paths_round_trip() {
        let root = tempfile::tempdir().unwrap();
        let mut long = root.path().to_path_buf();
        for i in 0..12 {
            long.push(format!("extended-path-component-{i:02}"));
        }
        fs::create_dir_all(&long).unwrap();
        let (_, _) = destination_parts(&long.join("checkpoint.bin")).unwrap();
        let full = fs::canonicalize(&long).unwrap().join("checkpoint.bin");
        write(&full, b"long").unwrap();
        assert_eq!(fs::read(full).unwrap(), b"long");

        let non_unicode = long.join(OsString::from_wide(&[b'x' as u16, 0xd800]));
        write(&non_unicode, b"wide").unwrap();
        assert_eq!(fs::read(non_unicode).unwrap(), b"wide");
    }

    #[test]
    fn cwd_child() {
        let Some(first) = std::env::var_os("XPLAT_CWD_FIRST") else {
            return;
        };
        let second = std::env::var_os("XPLAT_CWD_SECOND").unwrap();
        let first = PathBuf::from(first);
        let second = PathBuf::from(second);
        std::env::set_current_dir(&first).unwrap();
        let mut writer = AtomicWriteFile::open(r".\checkpoint.bin").unwrap();
        let discard = OpenOptions::new().open_with_staging_name("discard.bin", "stage.tmp");
        // The explicit profile requires a base longer than a short name.
        assert_eq!(discard.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        let discard = OpenOptions::new()
            .open_with_staging_name("discardable.bin", "stage.tmp")
            .unwrap();
        std::env::set_current_dir(&second).unwrap();
        writer.write_all(b"anchored").unwrap();
        writer.commit().unwrap();
        discard.discard().unwrap();
        assert_eq!(fs::read(first.join("checkpoint.bin")).unwrap(), b"anchored");
        assert!(!first.join("stage.tmp").exists());
        assert!(!second.join("checkpoint.bin").exists());
    }

    #[test]
    fn relative_destination_is_anchored_for_commit_and_discard() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "imp::windows::native_tests::cwd_child",
                "--nocapture",
            ])
            .env("XPLAT_CWD_FIRST", first.path())
            .env("XPLAT_CWD_SECOND", second.path())
            .status()
            .unwrap();
        assert!(status.success());
        assert!(first.path().join("checkpoint.bin").exists());
    }

    #[test]
    fn sharing_conflict_surfaces_without_retry() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("checkpoint.bin");
        write(&path, b"old").unwrap();
        let handle = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&path)
            .unwrap();
        let error = write(&path, b"new").unwrap_err();
        assert_eq!(error.outcome(), PublicationOutcome::Unknown);
        let code = error.io_error().raw_os_error().unwrap() as u32;
        assert!(
            matches!(code, ERROR_SHARING_VIOLATION | ERROR_ACCESS_DENIED),
            "{code}"
        );
        drop(handle);
        assert_eq!(fs::read(path).unwrap(), b"old");
        assert_eq!(fs::read(error.staging_path().unwrap()).unwrap(), b"new");
    }

    #[test]
    fn data_mapping_retains_original_bytes_or_blocks_replace() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("checkpoint.bin");
        write(&path, b"old").unwrap();
        let file = File::open(&path).unwrap();
        // SAFETY: file holds a live readable file handle; this creates a read-only mapping.
        let mapping = unsafe {
            CreateFileMappingW(
                file.as_raw_handle(),
                std::ptr::null(),
                PAGE_READONLY,
                0,
                0,
                std::ptr::null(),
            )
        };
        assert!(!mapping.is_null(), "{}", io::Error::last_os_error());
        // SAFETY: mapping is valid and the requested range is the size of the file.
        let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, 3) };
        assert!(!view.Value.is_null(), "{}", io::Error::last_os_error());
        let result = write(&path, b"new");
        // SAFETY: the read-only mapping contains three bytes and has not been unmapped.
        let old = unsafe { std::slice::from_raw_parts(view.Value.cast::<u8>(), 3) }.to_vec();
        // SAFETY: these handles belong to this test and are released exactly once.
        unsafe {
            UnmapViewOfFile(view);
            CloseHandle(mapping);
        }
        assert_eq!(old, b"old");
        match result {
            Ok(()) => assert_eq!(fs::read(path).unwrap(), b"new"),
            Err(error) => {
                let code = error.io_error().raw_os_error().unwrap() as u32;
                assert!(
                    matches!(code, ERROR_SHARING_VIOLATION | ERROR_ACCESS_DENIED),
                    "{code}"
                );
                assert_eq!(fs::read(path).unwrap(), b"old");
            }
        }
    }

    #[test]
    fn native_move_then_error_leaves_complete_new_destination() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("checkpoint.bin");
        for replace in [false, true] {
            if replace {
                write(&path, b"old").unwrap();
            }
            let mut staging =
                Staging::open(&OpenOptions::new(), &path, Some(OsStr::new("stage.tmp"))).unwrap();
            staging.file().write_all(b"new").unwrap();
            staging.sync_staging().unwrap();
            staging.prepare().unwrap();
            let result = publish_with(|flags| {
                move_file(&staging.name, &staging.destination, flags)?;
                Err(io::Error::from_raw_os_error(31))
            });
            assert_eq!(result.unwrap_err().raw_os_error(), Some(31));
            assert_eq!(fs::read(&path).unwrap(), b"new");
            assert!(!staging.path().unwrap().exists());
        }
    }
}
