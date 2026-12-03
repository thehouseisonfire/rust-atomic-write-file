//! Stream a replacement into a staging file, then explicitly publish it.
//!
//! The destination and its parent must be under application control. Coordinate
//! writers to the same destination externally. Commit installs a new file object.
//! On Unix it synchronizes the file and then the parent after rename. On Windows
//! it synchronizes the file and requests a write-through move. These operations
//! do not guarantee survival of arbitrary power loss.
//!
//! ```
//! use atomic_write_file_xplat::AtomicWriteFile;
//! use std::io::{self, Write};
//!
//! # fn main() -> io::Result<()> {
//! # let root = tempfile::tempdir()?;
//! let mut staged = AtomicWriteFile::open(root.path().join("checkpoint"))?;
//! staged.write_all(b"complete checkpoint")?;
//! staged.commit()?;
//! # Ok(())
//! # }
//! ```

#[cfg(not(any(unix, windows)))]
compile_error!("atomic-write-file-xplat supports Unix and Windows");

mod imp;
#[cfg(test)]
mod tests;

use std::ffi::OsStr;
use std::fmt;
use std::io::{self, IoSlice, Write};
use std::path::{Path, PathBuf};

/// The operation that failed during commit.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommitPhase {
    PrepareStaging,
    SyncStaging,
    Publish,
    SyncParent,
}

/// What the commit attempt established about publication.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PublicationOutcome {
    /// The attempt stopped before publication.
    NotPublished,
    /// Publication was attempted. Inspect the destination before retrying.
    Unknown,
    /// The new file was published before a later operation failed.
    Published,
}

/// A commit failure with recovery information.
#[derive(Debug)]
pub struct CommitError {
    phase: CommitPhase,
    outcome: PublicationOutcome,
    source: io::Error,
    staging_path: Option<PathBuf>,
}

impl CommitError {
    pub fn phase(&self) -> CommitPhase {
        self.phase
    }

    pub fn outcome(&self) -> PublicationOutcome {
        self.outcome
    }

    pub fn io_error(&self) -> &io::Error {
        &self.source
    }

    /// Returns a diagnostic path to staging that may remain.
    ///
    /// A namespaced path can be missing or reused by the time it is examined.
    /// Coordinate with other writers before inspecting or removing it.
    pub fn staging_path(&self) -> Option<&Path> {
        self.staging_path.as_deref()
    }

    /// Returns the original error, preserving any raw OS error code.
    pub fn into_io_error(self) -> io::Error {
        self.source
    }
}

impl fmt::Display for CommitError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{:?} ({:?}): {}",
            self.phase, self.outcome, self.source
        )
    }
}

impl std::error::Error for CommitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Options for creating the replacement writer.
#[derive(Clone, Debug)]
pub struct OpenOptions {
    #[cfg(unix)]
    mode: u32,
    retain_staging_on_sync_error: bool,
}

impl Default for OpenOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl OpenOptions {
    pub fn new() -> Self {
        Self {
            #[cfg(unix)]
            mode: 0o600,
            retain_staging_on_sync_error: false,
        }
    }

    /// Sets the Unix creation mode before the process umask is applied.
    #[cfg(unix)]
    pub fn mode(&mut self, mode: u32) -> &mut Self {
        self.mode = mode;
        self
    }

    /// Preserves any named staging when preparation or staging sync fails.
    ///
    /// Ambiguous publication failures always preserve remaining staging.
    pub fn retain_staging_on_sync_error(&mut self, retain: bool) -> &mut Self {
        self.retain_staging_on_sync_error = retain;
        self
    }

    pub fn open(&self, destination: impl AsRef<Path>) -> io::Result<AtomicWriteFile> {
        self.open_inner(destination.as_ref(), None)
    }

    /// Creates staging with a caller-chosen sibling filename.
    ///
    /// Explicit naming accepts ordinary ASCII destination and staging names.
    /// The names must differ ignoring ASCII case. On Windows the destination
    /// base before the first dot must also exceed eight bytes to exclude
    /// short-name aliases. An existing staging name returns `AlreadyExists`.
    pub fn open_with_staging_name(
        &self,
        destination: impl AsRef<Path>,
        staging_name: impl AsRef<OsStr>,
    ) -> io::Result<AtomicWriteFile> {
        self.open_inner(destination.as_ref(), Some(staging_name.as_ref()))
    }

    fn open_inner(&self, destination: &Path, name: Option<&OsStr>) -> io::Result<AtomicWriteFile> {
        Ok(AtomicWriteFile {
            staging: imp::Staging::open(self, destination, name)?,
            cleanup: true,
            retain_staging_on_sync_error: self.retain_staging_on_sync_error,
        })
    }
}

/// An uncommitted replacement file. Dropping it attempts to discard staging.
#[derive(Debug)]
pub struct AtomicWriteFile {
    staging: imp::Staging,
    cleanup: bool,
    retain_staging_on_sync_error: bool,
}

impl AtomicWriteFile {
    pub fn open(destination: impl AsRef<Path>) -> io::Result<Self> {
        OpenOptions::new().open(destination)
    }

    /// Publishes the staged data. Reopen the destination before retrying an error.
    pub fn commit(self) -> io::Result<()> {
        self.commit_detailed().map_err(CommitError::into_io_error)
    }

    /// Publishes the staged data and reports the boundary of any failure.
    pub fn commit_detailed(mut self) -> Result<(), CommitError> {
        use CommitPhase::*;
        use PublicationOutcome::*;

        let pre_publish = self
            .staging
            .sync_staging()
            .map_err(|error| (SyncStaging, error))
            .and_then(|()| self.staging.prepare());
        if let Err((phase, source)) = pre_publish {
            let staging_path =
                if self.retain_staging_on_sync_error || self.staging.remove().is_err() {
                    self.staging.path()
                } else {
                    None
                };
            self.cleanup = false;
            return Err(CommitError {
                phase,
                outcome: NotPublished,
                source,
                staging_path,
            });
        }

        // Once publication is attempted the staging name may have been consumed.
        self.cleanup = false;
        self.staging.publish().map_err(|source| CommitError {
            phase: Publish,
            outcome: Unknown,
            source,
            staging_path: self.staging.path(),
        })?;
        #[cfg(unix)]
        self.staging.sync_parent().map_err(|source| CommitError {
            phase: SyncParent,
            outcome: Published,
            source,
            staging_path: None,
        })?;
        Ok(())
    }

    /// Removes owned staging and reports any cleanup error.
    pub fn discard(mut self) -> io::Result<()> {
        self.cleanup = false;
        self.staging.remove()
    }

    /// Releases a named staging file without publishing or synchronizing it.
    ///
    /// Returns `None` for an unnamed file, which is released on close.
    pub fn keep_staging(mut self) -> Option<PathBuf> {
        self.cleanup = false;
        self.staging.path()
    }
}

impl Write for AtomicWriteFile {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.staging.file().write(bytes)
    }

    fn write_vectored(&mut self, bytes: &[IoSlice<'_>]) -> io::Result<usize> {
        self.staging.file().write_vectored(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.staging.file().flush()
    }
}

impl Drop for AtomicWriteFile {
    fn drop(&mut self) {
        if self.cleanup {
            let _ = self.staging.remove();
        }
    }
}

fn invalid_path(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn distinct_ascii_names(destination: &OsStr, staging: &OsStr) -> io::Result<()> {
    let destination = destination.as_encoded_bytes();
    let staging = staging.as_encoded_bytes();
    if !destination.is_ascii() || !staging.is_ascii() || destination.eq_ignore_ascii_case(staging) {
        return Err(invalid_path(
            "explicit staging requires distinct ASCII names",
        ));
    }
    Ok(())
}
