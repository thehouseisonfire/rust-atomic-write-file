# atomic-write-file-xplat

An independent prototype based on Andrea Corbellini's
[atomic-write-file 0.3.1](https://github.com/andreacorbellini/rust-atomic-write-file/tree/v0.3.1).
It retains upstream's BSD-3-Clause license and Unix publication machinery.
The portable API streams a replacement into staging and reports which part of
publication or synchronization failed.

```rust
use atomic_write_file_xplat::AtomicWriteFile;
use std::io::Write;

let mut file = AtomicWriteFile::open("checkpoint.bin")?;
file.write_all(b"new snapshot")?;
file.commit()?;
# Ok::<(), std::io::Error>(())
```

Commit installs a new file object. Its metadata comes from staging. On Unix,
the writer syncs staging, renames it within the open directory and syncs the
directory. On Windows it uses an exclusive staging file, flushes it, closes
its handle and requests a same-directory write-through move.

Use `commit_detailed` when recovery depends on the failure boundary.

| Outcome | Recovery |
| --- | --- |
| `NotPublished` | Start over from the input or inspect retained staging. |
| `Unknown` | Reopen the destination under application coordination before retrying. Remaining staging is preserved. |
| `Published` | Handle the synchronization failure with the new file already installed. |

The ordinary API owns staging and attempts to remove it when dropped. Use
explicit sibling names only when your application already owns the recovery
procedure. Coordinate cleanup with writers and treat every diagnostic path
as a name that may have been reused.

The contract assumes trusted directories and coordinated writers. Windows
process-interruption claims are limited to qualified local fixed NTFS roots.
The Windows path API accepts ordinary relative and drive-absolute paths and
local extended-length paths. UNC and device namespaces are outside the
supported profile. File and directory sync requests do not guarantee survival
of arbitrary power loss.

Rust 1.85 or newer. The prototype supports Unix and Windows. The
`unnamed-tmpfile` feature is enabled by default and uses Linux unnamed
staging where supported. Explicit staging always uses exclusive named
creation.
