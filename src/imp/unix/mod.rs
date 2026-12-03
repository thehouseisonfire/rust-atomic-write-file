// Directory-relative creation, linking, replacement and synchronization are
// adapted from atomic-write-file 0.3.1, copyright Andrea Corbellini.
use crate::{CommitPhase, OpenOptions, distinct_ascii_names, invalid_path};
use nix::errno::Errno;
use nix::fcntl::{OFlag, open, openat, renameat};
use nix::sys::stat::Mode;
use nix::unistd::{UnlinkatFlags, fsync, unlinkat};
use rand::RngExt;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub(crate) struct Staging {
    dir: OwnedFd,
    parent: PathBuf,
    destination: OsString,
    file: Option<File>,
    name: Option<OsString>,
}

impl Staging {
    pub(crate) fn open(
        options: &OpenOptions,
        path: &Path,
        explicit: Option<&OsStr>,
    ) -> io::Result<Self> {
        let leaf = path
            .as_os_str()
            .as_bytes()
            .rsplit(|byte| *byte == b'/')
            .next()
            .unwrap_or_default();
        check_component(OsStr::from_bytes(leaf))?;
        let path = std::path::absolute(path)?;
        let destination = path.file_name().expect("validated leaf").to_owned();
        let parent = path.parent().expect("absolute path with a leaf").to_owned();
        if let Some(name) = explicit {
            check_component(name)?;
            distinct_ascii_names(&destination, name)?;
        }
        let dir = open(
            &parent,
            OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?;
        let mode = Mode::from_bits_truncate(options.mode as _);
        let (file, name) = match explicit {
            Some(name) => (create_named(&dir, name, mode)?, Some(name.to_owned())),
            None => create_default(&dir, &destination, mode)?,
        };
        Ok(Self {
            dir,
            parent,
            destination,
            file: Some(file),
            name,
        })
    }

    pub(crate) fn file(&mut self) -> &mut File {
        self.file.as_mut().expect("writer is live")
    }

    pub(crate) fn path(&self) -> Option<PathBuf> {
        self.name.as_ref().map(|name| self.parent.join(name))
    }

    pub(crate) fn sync_staging(&mut self) -> io::Result<()> {
        #[cfg(test)]
        crate::tests::phase(CommitPhase::SyncStaging)?;
        self.file().sync_all()
    }

    pub(crate) fn prepare(&mut self) -> Result<(), (CommitPhase, io::Error)> {
        #[cfg(all(target_os = "linux", feature = "unnamed-tmpfile"))]
        if self.name.is_none() {
            use nix::fcntl::AtFlags;
            use nix::unistd::{fdatasync, linkat};
            use std::os::fd::AsRawFd;

            let file = self.file.as_ref().expect("writer is live");
            let source = format!("/proc/self/fd/{}", file.as_raw_fd());
            #[cfg(test)]
            crate::tests::phase(CommitPhase::PrepareStaging)
                .map_err(|error| (CommitPhase::PrepareStaging, error))?;
            let ((), name) = with_name(&self.destination, |name| {
                linkat(
                    &self.dir,
                    source.as_str(),
                    &self.dir,
                    name,
                    AtFlags::AT_SYMLINK_FOLLOW,
                )
            })
            .map_err(|error| (CommitPhase::PrepareStaging, error))?;
            self.name = Some(name);

            // Some filesystems ignore sync on the inode until it has a name.
            #[cfg(test)]
            crate::tests::phase(CommitPhase::SyncStaging)
                .map_err(|error| (CommitPhase::SyncStaging, error))?;
            fdatasync(file).map_err(|error| (CommitPhase::SyncStaging, error.into()))?;
        }
        Ok(())
    }

    pub(crate) fn publish(&mut self) -> io::Result<()> {
        #[cfg(test)]
        crate::tests::phase(CommitPhase::Publish)?;
        let name = self.name.as_deref().expect("staging has been prepared");
        renameat(&self.dir, name, &self.dir, self.destination.as_os_str())?;
        self.name = None;
        Ok(())
    }

    pub(crate) fn sync_parent(&self) -> io::Result<()> {
        #[cfg(test)]
        crate::tests::phase(CommitPhase::SyncParent)?;
        fsync(&self.dir)?;
        Ok(())
    }

    pub(crate) fn remove(&mut self) -> io::Result<()> {
        self.file.take();
        if let Some(name) = self.name.as_deref() {
            unlinkat(&self.dir, name, UnlinkatFlags::NoRemoveDir)?;
            self.name = None;
            fsync(&self.dir)?;
        }
        Ok(())
    }
}

fn check_component(name: &OsStr) -> io::Result<()> {
    let raw = name.as_bytes();
    if raw.is_empty() || raw == b"." || raw == b".." || raw.contains(&b'/') || raw.contains(&0) {
        return Err(invalid_path("expected an ordinary sibling filename"));
    }
    Ok(())
}

fn create_named(dir: &OwnedFd, name: &OsStr, mode: Mode) -> nix::Result<File> {
    let flags = OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_CLOEXEC;
    openat(dir, name, flags, mode).map(File::from)
}

fn create_default(
    dir: &OwnedFd,
    destination: &OsStr,
    mode: Mode,
) -> io::Result<(File, Option<OsString>)> {
    #[cfg(all(target_os = "linux", feature = "unnamed-tmpfile"))]
    if Path::new("/proc/self/fd").is_dir() {
        let flags = OFlag::O_WRONLY | OFlag::O_TMPFILE | OFlag::O_CLOEXEC;
        match openat(dir, ".", flags, mode) {
            Ok(fd) => return Ok((File::from(fd), None)),
            Err(Errno::ENOTSUP | Errno::EISDIR) => {}
            Err(error) => return Err(error.into()),
        }
    }
    let (file, name) = with_name(destination, |name| create_named(dir, name, mode))?;
    Ok((file, Some(name)))
}

fn with_name<T>(
    destination: &OsStr,
    mut create: impl FnMut(&OsStr) -> nix::Result<T>,
) -> io::Result<(T, OsString)> {
    let mut rng = rand::rng();
    for _ in 0..64 {
        let name = OsString::from(format!(".87{:016x}", rng.random::<u64>()));
        if name
            .as_encoded_bytes()
            .eq_ignore_ascii_case(destination.as_encoded_bytes())
        {
            continue;
        }
        match create(&name) {
            Ok(value) => return Ok((value, name)),
            Err(Errno::EEXIST) => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Err(Errno::EEXIST.into())
}
