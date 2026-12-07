use std::{io, path::PathBuf};

/// Errors produced by archive operations.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Io(#[from] io::Error),
    #[error("{}: {source}", path.display())]
    IoAt {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("operation cancelled")]
    Cancelled,
    #[error("a password is required")]
    PasswordRequired,
    #[error("wrong password (or corrupt encrypted data)")]
    WrongPassword,
    #[error("unsupported or unrecognized archive format")]
    UnsupportedFormat,
    #[error("{0}")]
    Unsupported(String),
    #[error("data error (CRC mismatch) in {0}")]
    DataError(String),
    #[error("{0}")]
    Archive(String),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    pub fn io_at(path: impl Into<PathBuf>, source: io::Error) -> Self {
        Error::IoAt {
            path: path.into(),
            source,
        }
    }

    pub fn archive(msg: impl Into<String>) -> Self {
        Error::Archive(msg.into())
    }

    /// True when retrying with a (different) password may help.
    pub fn needs_password(&self) -> bool {
        matches!(self, Error::PasswordRequired | Error::WrongPassword)
    }
}

/// Marker payload used to tunnel cancellation through `io::Error`.
#[derive(Debug)]
pub(crate) struct CancelledMarker;

impl std::fmt::Display for CancelledMarker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("operation cancelled")
    }
}
impl std::error::Error for CancelledMarker {}

pub(crate) fn cancelled_io() -> io::Error {
    // Not `Interrupted`: std's read_exact/write_all silently retry on that kind.
    io::Error::other(CancelledMarker)
}

pub(crate) fn is_cancel_io(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|inner| inner.is::<CancelledMarker>())
}

impl From<sevenz_rust2::Error> for Error {
    fn from(e: sevenz_rust2::Error) -> Self {
        use sevenz_rust2::Error as E;
        match e {
            E::PasswordRequired => Error::PasswordRequired,
            E::MaybeBadPassword(_) => Error::WrongPassword,
            E::ChecksumVerificationFailed => Error::DataError("7z stream".into()),
            E::Io(io, _) | E::FileOpen(io, _) => {
                if is_cancel_io(&io) {
                    Error::Cancelled
                } else {
                    Error::Io(io)
                }
            }
            E::BadSignature(_) => Error::UnsupportedFormat,
            E::UnsupportedCompressionMethod(m) => {
                Error::Unsupported(format!("unsupported 7z compression method: {m}"))
            }
            other => Error::Archive(format!("7z: {other}")),
        }
    }
}

impl From<zip::result::ZipError> for Error {
    fn from(e: zip::result::ZipError) -> Self {
        use zip::result::ZipError as Z;
        match e {
            Z::Io(io) => {
                if is_cancel_io(&io) {
                    Error::Cancelled
                } else if io.to_string().to_ascii_lowercase().contains("password")
                    || io.to_string().contains("HMAC")
                {
                    Error::WrongPassword
                } else if io.to_string().contains("checksum") || io.to_string().contains("CRC") {
                    Error::DataError(io.to_string())
                } else {
                    Error::Io(io)
                }
            }
            Z::InvalidPassword => Error::WrongPassword,
            Z::UnsupportedArchive(msg) if msg == Z::PASSWORD_REQUIRED => Error::PasswordRequired,
            Z::UnsupportedArchive(msg) => Error::Unsupported(format!("zip: {msg}")),
            Z::CompressionMethodNotSupported(m) => {
                Error::Unsupported(format!("zip: compression method {m} is not supported"))
            }
            other => Error::Archive(format!("zip: {other}")),
        }
    }
}

/// Convert an `io::Error` coming out of a codec into our error, recognising cancellation.
pub(crate) fn from_io(e: io::Error) -> Error {
    if is_cancel_io(&e) {
        Error::Cancelled
    } else {
        Error::Io(e)
    }
}
