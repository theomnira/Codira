//! Copyright (c) 2026 Omnira CJSC / Author: Tunjay Akbarli / Date: December 21, 2026 / Functionality: Error type shared by every CAPSR component.

use std::{fmt, io};

/// Result alias.
pub type Result<T> = std::result::Result<T, Error>;

/// Every failure CAPSR code can report. Callers on the load path map any of
/// these to a private fallback mapping; nothing here is fatal by itself.
#[derive(Debug)]
pub enum Error {
    /// I/O error with context.
    Io { context: String, source: io::Error },
    /// Read outside the input (offset, length, input size).
    OutOfBounds {
        what: &'static str,
        offset: u64,
        len: u64,
        size: u64,
    },
    /// Checked arithmetic failed.
    Overflow(&'static str),
    /// Structurally invalid ELF.
    BadElf(String),
    /// Valid ELF that CAPSR does not handle (class, machine, ...).
    Unsupported(String),
    /// A relocation targets the immutable core.
    RelocInCore {
        reloc_offset: u64,
        core_start: u64,
        core_end: u64,
    },
    /// Manifest or store inconsistency.
    BadManifest(String),
    /// Store content does not match its hashes.
    HashMismatch { page: u64 },
    /// Command line error.
    Usage(String),
    /// JSON (de)serialization error.
    Json(String),
}

impl Error {
    /// Wraps an I/O error with a context string.
    pub fn io(context: impl Into<String>, source: io::Error) -> Self {
        Error::Io {
            context: context.into(),
            source,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io { context, source } => write!(f, "{context}: {source}"),
            Error::OutOfBounds {
                what,
                offset,
                len,
                size,
            } => write!(
                f,
                "{what}: range [{offset:#x}, +{len:#x}) is outside the input ({size:#x} bytes)"
            ),
            Error::Overflow(what) => write!(f, "arithmetic overflow in {what}"),
            Error::BadElf(m) => write!(f, "malformed ELF: {m}"),
            Error::Unsupported(m) => write!(f, "unsupported ELF: {m}"),
            Error::RelocInCore {
                reloc_offset,
                core_start,
                core_end,
            } => write!(
                f,
                "refusing to share core pages: dynamic relocation at {reloc_offset:#x} (page {:#x}) \
                 lies inside the immutable core [{core_start:#x}, {core_end:#x}); core pages must be \
                 relocation-free",
                reloc_offset >> crate::consts::PAGE_SHIFT
            ),
            Error::BadManifest(m) => write!(f, "invalid manifest/store: {m}"),
            Error::HashMismatch { page } => write!(f, "store page {page} does not match its hash"),
            Error::Usage(m) => write!(f, "{m}"),
            Error::Json(m) => write!(f, "json: {m}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::Json(e.to_string())
    }
}
