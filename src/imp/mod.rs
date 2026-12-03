#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub(crate) use unix::Staging;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::Staging;
