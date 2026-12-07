# Atomic Write File Xplat

[![Crate](https://img.shields.io/crates/v/atomic-write-file-xplat)](https://crates.io/crates/atomic-write-file-xplat)
[![Documentation](https://img.shields.io/docsrs/atomic-write-file-xplat)](https://docs.rs/atomic-write-file-xplat)
[![Build status](https://img.shields.io/github/actions/workflow/status/thehouseisonfire/rust-atomic-write-file/ci.yml?branch=prototype%2Fxplat-writer)](https://github.com/thehouseisonfire/rust-atomic-write-file/actions/workflows/ci.yml?query=branch%3Aprototype%2Fxplat-writer)

`atomic-write-file-xplat` lets you write a replacement file on Unix and
Windows. It writes to a staging file in the destination directory and installs
the replacement when you call `commit()`. Until then, the destination keeps
its original contents, if any.

This independent fork focuses on applications that need to recover when a
commit fails. It adds `commit_detailed()` to report how far the replacement
got, and `OpenOptions` lets applications choose a staging name for their own
recovery procedure. It is based on [Andrea Corbellini's atomic-write-file
0.3.1](https://github.com/andreacorbellini/rust-atomic-write-file/tree/v0.3.1).

## Motivation and example

Opening a checkpoint with `std::fs::File::create` truncates any existing file.
If reading the new checkpoint fails halfway through, the previous checkpoint
is already gone. With `AtomicWriteFile`, you can stream the new contents and
commit only after the input has been read successfully.

```rust
use atomic_write_file_xplat::AtomicWriteFile;
use std::io::{self, Read};
use std::path::Path;

fn save_checkpoint(path: &Path, mut input: impl Read) -> io::Result<()> {
    let mut file = AtomicWriteFile::open(path)?;
    io::copy(&mut input, &mut file)?;
    file.commit()
}
```

If `io::copy` returns an error, the writer is dropped and attempts to remove
the staging file. The destination stays as it was.

## Recovering from a commit error

Use `commit_detailed()` when recovery depends on whether the replacement
happened. The error includes the failed phase, the underlying I/O error, and a
publication outcome.

| Outcome | What it means | What to do |
| --- | --- | --- |
| `NotPublished` | The attempt stopped before trying to replace the destination. | Retry from the original input or verify any retained staging before using it. |
| `Unknown` | The replacement was attempted and its result could not be confirmed. | Reopen and check the destination under application coordination before retrying. Any remaining staging is preserved. |
| `Published` | The new file was installed before a later synchronization step failed. | Handle the synchronization failure with the replacement already in place. |

Use `OpenOptions::open_with_staging_name()` for a caller-chosen sibling name
only if the application manages recovery. Coordinate inspection and cleanup
with other writers. A diagnostic staging path can be missing or point to a
file created by a later attempt.

## Platform behavior

Commit installs a new file with the staging file's metadata. Use trusted
directories and coordinate writers that share a destination.

- **Unix** syncs the staging file, renames it within the open parent directory,
  and syncs that directory. The default `unnamed-tmpfile` feature uses unnamed
  staging on Linux where supported. A caller-chosen staging name is created
  exclusively.
- **Windows** flushes and closes the exclusively created staging file, then
  requests a same-directory write-through move. Process-interruption evidence
  covers qualified local fixed NTFS volumes. The path API accepts ordinary
  relative and drive-absolute paths and local extended-length paths. UNC and
  device namespaces are outside the supported profile.

File and directory synchronization requests depend on the filesystem and
storage device. They cannot guarantee survival of arbitrary power loss.

## Documentation

See the [API documentation on docs.rs](https://docs.rs/atomic-write-file-xplat)
for staging options, error types, and platform details. Source and validation
workflows are available on the [fork's GitHub
branch](https://github.com/thehouseisonfire/rust-atomic-write-file/tree/prototype/xplat-writer).
