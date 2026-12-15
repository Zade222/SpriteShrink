//! Declares the error handling types for the sprite-shrink library.
//!
//! This module defines the `SpriteShrinkError` enum, which encapsulates
//! all possible failure conditions that can occur during the core
//! archiving and compression processes. By centralizing error
//! definitions here, the library provides a clear and consistent
//! error-handling mechanism.
use std::io;

use thiserror::Error;

use crate::{
    archive::ArchiveError, parsing::ParsingError, processing::ProcessingError,
    serialization::SerializationError,
};

/// Represents all possible errors that can occur within the library.
///
/// This enum centralizes failure conditions that arise during the core
/// processes of compression, archiving, and data verification. It is
/// designed to be used by applications that consume this library,
/// providing clear, specific error variants and surface interior errors
/// for robust handling.
///
/// The variants that wrap a module's error display that error's own
/// message, so a host that prints a `SpriteShrinkError` shows what went
/// wrong rather than only which stage failed.
#[derive(Error, Debug)]
pub enum SpriteShrinkError {
    #[error(transparent)]
    Archive(ArchiveError),

    #[error(transparent)]
    Parsing(#[from] ParsingError),

    #[error(transparent)]
    Processing(ProcessingError),

    #[error(transparent)]
    Serialization(SerializationError),

    #[error(transparent)]
    Io(#[from] io::Error),

    #[error("An external error occurred: {0}")]
    External(Box<dyn std::error::Error + Send + Sync>),

    #[error("Operation cancelled by user")]
    Cancelled,
}

impl SpriteShrinkError {
    /// The archive's format version, if this is the error for an archive
    /// whose format version this library doesn't read.
    #[must_use]
    pub fn unsupported_version(&self) -> Option<u32> {
        match self {
            Self::Parsing(ParsingError::InvalidFileVersion(version)) => {
                Some(*version)
            }
            _ => None,
        }
    }
}

/// Converts an `ArchiveError` into a `SpriteShrinkError`.
///
/// This implementation allows for the ergonomic propagation of errors from
/// the archive module into the library's top-level error type. It wraps most
/// archive-specific errors within the `SpriteShrinkError::Archive` variant.
///
/// A special case is handled for `ArchiveError::Cancelled` to ensure that a
/// user-initiated cancellation is preserved as the top-level
/// `SpriteShrinkError::Cancelled` variant, allowing for specific cancellation
/// logic in the calling application.
impl From<ArchiveError> for SpriteShrinkError {
    fn from(err: ArchiveError) -> Self {
        match err {
            ArchiveError::Cancelled => SpriteShrinkError::Cancelled,
            _ => SpriteShrinkError::Archive(err),
        }
    }
}

/// Converts a `ProcessingError` into a `SpriteShrinkError`.
///
/// This implementation allows for the ergonomic propagation of errors from
/// the data processing module into the library's top-level error type. It
/// wraps most processing-specific errors within the
/// `SpriteShrinkError::Processing` variant.
///
/// A special case is handled for `ProcessingError::Cancelled` to ensure that a
/// user-initiated cancellation is preserved as the top-level
/// `SpriteShrinkError::Cancelled` variant, allowing for specific cancellation
/// logic in the calling application.
impl From<ProcessingError> for SpriteShrinkError {
    fn from(err: ProcessingError) -> Self {
        match err {
            ProcessingError::Cancelled => SpriteShrinkError::Cancelled,
            _ => SpriteShrinkError::Processing(err),
        }
    }
}

/// Converts a `SerializationError` into a `SpriteShrinkError`.
///
/// This implementation allows for the ergonomic propagation of errors from
/// the data serialization module into the library's top-level error type. It
/// wraps most serialization-specific errors within the
/// `SpriteShrinkError::Serialization` variant.
///
/// A special case is handled for `SerializationError::Cancelled` to ensure
/// that a user-initiated cancellation is preserved as the top-level
/// `SpriteShrinkError::Cancelled` variant, allowing for specific cancellation
/// logic in the calling application.
impl From<SerializationError> for SpriteShrinkError {
    fn from(err: SerializationError) -> Self {
        match err {
            SerializationError::Cancelled => SpriteShrinkError::Cancelled,
            _ => SpriteShrinkError::Serialization(err),
        }
    }
}

/// Provides a common interface for error types to indicate cancellation.
///
/// This trait is implemented by error enums throughout the crate to provide a
/// consistent way to check if an error represents a user-initiated
/// cancellation (e.g., via a Ctrl+C signal). It allows higher-level logic
/// to handle cancellation gracefully without needing to match against specific
/// error variants from different modules.
pub trait IsCancelled {
    /// Returns `true` if the error represents a user-initiated cancellation.
    fn is_cancelled(&self) -> bool;
}

/// Checks if the error represents a user-initiated cancellation.
///
/// This implementation of the `IsCancelled` trait allows the application to
/// distinguish between regular errors and a cancellation event (e.g., the user
/// pressing Ctrl+C). It is used to ensure that the application can shut down
/// gracefully without treating a cancellation as a critical failure.
///
/// # Returns
///
/// * `true` if the error is `SpriteShrinkError::Cancelled`.
/// * `false` for all other `SpriteShrinkError` variants.
impl IsCancelled for SpriteShrinkError {
    fn is_cancelled(&self) -> bool {
        matches!(self, SpriteShrinkError::Cancelled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapped_errors_display_their_own_message() {
        let cases: [(SpriteShrinkError, &str); 6] = [
            (
                SpriteShrinkError::Archive(ArchiveError::ZstdError(
                    "Src size is incorrect".to_string(),
                )),
                "Zstd error: Src size is incorrect",
            ),
            (
                SpriteShrinkError::Archive(ArchiveError::Io(io::Error::other(
                    "disk full",
                ))),
                "disk full",
            ),
            (
                ParsingError::InvalidHeader("Bad magic.".to_string()).into(),
                "File header is malformed. Bad magic.",
            ),
            (
                SpriteShrinkError::Processing(
                    ProcessingError::SeekOutOfBounds(
                        "past the end".to_string(),
                    ),
                ),
                "Seek request is outside the file bounds: past the end",
            ),
            (
                SpriteShrinkError::Serialization(
                    SerializationError::ArchiveTooLarge(
                        "too many files".to_string(),
                    ),
                ),
                "Archive is too large for the format: too many files",
            ),
            (io::Error::other("missing.bin").into(), "missing.bin"),
        ];

        for (error, message) in cases {
            assert_eq!(error.to_string(), message);
        }
    }

    #[test]
    fn a_cancellation_stays_a_cancellation_at_the_top_level() {
        let cancelled = [
            SpriteShrinkError::from(ArchiveError::Cancelled),
            SpriteShrinkError::from(ProcessingError::Cancelled),
            SpriteShrinkError::from(SerializationError::Cancelled),
        ];

        for error in cancelled {
            assert!(matches!(error, SpriteShrinkError::Cancelled), "{error:?}");
            assert!(error.is_cancelled());
        }
    }

    #[test]
    fn other_module_errors_are_wrapped_and_not_cancelled() {
        let archive = SpriteShrinkError::from(ArchiveError::External(
            "host failed".to_string(),
        ));
        assert!(matches!(archive, SpriteShrinkError::Archive(_)));

        let processing = SpriteShrinkError::from(ProcessingError::External(
            "host failed".to_string(),
        ));
        assert!(matches!(processing, SpriteShrinkError::Processing(_)));

        let serialization = SpriteShrinkError::from(
            SerializationError::External("host failed".to_string()),
        );
        assert!(matches!(serialization, SpriteShrinkError::Serialization(_)));

        let parsing =
            SpriteShrinkError::from(ParsingError::InvalidHeader(String::new()));
        assert!(matches!(parsing, SpriteShrinkError::Parsing(_)));

        for error in [archive, processing, serialization, parsing] {
            assert!(!error.is_cancelled(), "{error:?}");
        }
    }
}
