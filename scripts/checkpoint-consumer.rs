use atomic_write_file_xplat::{AtomicWriteFile, OpenOptions, PublicationOutcome};
use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;

fn checkpoint(path: &Path, input: impl Read, expected: u64) -> io::Result<()> {
    let mut write = AtomicWriteFile::open(path)?;
    let limit = expected
        .checked_add(1)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "size limit overflow"))?;
    if io::copy(&mut input.take(limit), &mut write)? != expected {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "length mismatch"));
    }
    write.commit()
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::args_os().nth(1).expect("root argument");
    fs::create_dir_all(&root)?;
    let root = Path::new(&root);
    let path = root.join("checkpoint.bin");
    checkpoint(&path, &b"old"[..], 3)?;
    let error = checkpoint(&path, &b"short"[..], 8).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(fs::read(&path)?, b"old");
    checkpoint(&path, &b"new"[..], 3)?;
    assert_eq!(fs::read(&path)?, b"new");

    // Exercise recovery after a publishing failure. A directory cannot be
    // replaced with a file, so our application can inspect the result safely.
    let occupied = root.join("occupied-directory");
    fs::create_dir(&occupied)?;
    let mut write = OpenOptions::new().open_with_staging_name(&occupied, "checkpoint-stage.tmp")?;
    write.write_all(b"candidate")?;
    let error = write.commit_detailed().unwrap_err();
    assert_eq!(error.outcome(), PublicationOutcome::Unknown);
    assert!(occupied.is_dir());
    let retained = error.staging_path().expect("ambiguous staging path");
    assert_eq!(fs::read(retained)?, b"candidate");
    fs::remove_file(retained)?;
    Ok(())
}
