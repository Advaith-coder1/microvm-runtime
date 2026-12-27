//! Crate-wide error type. kvm-ioctls errors are converted through the `KvmExt` helper.

use std::fmt;
use std::io;

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Kvm(String),
    Vmm(String),
    Boot(String),
    Snapshot(String),
    Unsupported(String),
    Usage(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "I/O error: {e}"),
            Error::Kvm(m) => write!(f, "KVM error: {m}"),
            Error::Vmm(m) => write!(f, "VMM error: {m}"),
            Error::Boot(m) => write!(f, "boot error: {m}"),
            Error::Snapshot(m) => write!(f, "snapshot error: {m}"),
            Error::Unsupported(m) => write!(f, "not supported yet: {m}"),
            Error::Usage(m) => write!(f, "usage error: {m}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

pub trait KvmExt<T> {
    fn kvm(self) -> Result<T>;
}

impl<T, E: fmt::Display> KvmExt<T> for std::result::Result<T, E> {
    fn kvm(self) -> Result<T> {
        self.map_err(|e| Error::Kvm(e.to_string()))
    }
}
